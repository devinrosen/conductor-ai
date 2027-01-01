//! What git says about the PR's branch. Every command only reads refs and the worktree.
//! `merge-tree --write-tree` adds loose objects to the object store, and nothing points at them.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use regex_lite::Regex;
use toml::{Table, Value};

use super::super::accepted_findings::{state_at, FindingsState};
use super::super::accepted_tests::{is_ancestor, short};
use super::super::device_on_base::git_run;
use super::super::posted_review::is_sha;
use super::super::removed_tests::removed_tests;
use super::super::review_state::model::prefix_chars;
use super::super::VERIFY_CONFIG_PATH;
use super::{
    one_line, Base, CoversHead, Pr, Read, VerifyRecipe, FETCH_FAILED, HAND_CHANGES_UNKNOWN,
    MERGE_NOT_REDONE,
};
use crate::git::file_at_ref;
use crate::workflow::review_acceptance::FindingAcceptance;

/// The most characters of a diff shown at the merge gate.
const MAX_DIFF: usize = 3000;
const PIPELINE_TOML: &str = ".conductor/pipeline.toml";
/// `[ci] runs_on_prs` and its old name (#4605).
const RUNS_ON_PRS: &str = "runs_on_prs";
const PR_CHECKS: &str = "pr_checks";

/// The commit checked out at `repo`.
pub(super) fn local_head(repo: &Path) -> Result<String, String> {
    git(repo, &["rev-parse", "HEAD"]).map(|out| out.trim().to_string())
}

/// How the commit checked out at `repo` differs from `pr_head` (#4766): the commits `pr_head`
/// lacks, oldest first, and the counts both ways. `None` when git can't tell, for example when
/// `pr_head` isn't in the object store.
pub(super) fn local_ahead(repo: &Path, pr_head: &str) -> Option<super::LocalAhead> {
    if !is_sha(pr_head) {
        return None;
    }
    git(repo, &["cat-file", "-e", &format!("{pr_head}^{{commit}}")]).ok()?;
    let counts = git(
        repo,
        &[
            "rev-list",
            "--left-right",
            "--count",
            &format!("{pr_head}...HEAD"),
        ],
    )
    .ok()?;
    let mut counts = counts.split_whitespace().map(str::parse::<u32>);
    let (Some(Ok(behind)), Some(Ok(ahead))) = (counts.next(), counts.next()) else {
        return None;
    };
    let log = git(
        repo,
        &[
            "log",
            "--reverse",
            "--format=%H%x1f%s",
            &format!("{pr_head}..HEAD"),
        ],
    )
    .ok()?;
    let commits = log
        .lines()
        .filter_map(|line| {
            let (sha, subject) = line.split_once('\u{1f}')?;
            Some(super::LocalCommit {
                sha: sha.to_string(),
                subject: subject.to_string(),
            })
        })
        .take(super::MAX_LOCAL_COMMITS)
        .collect();
    Some(super::LocalAhead {
        commits,
        ahead,
        behind,
    })
}

/// Whether the branch has the recipe at `path`. Only a missing one needs the history.
pub(super) fn verify_recipe(
    repo: &Path,
    path: &str,
    history: &Result<&History, String>,
) -> Result<VerifyRecipe, String> {
    if repo.join(path).is_file() {
        return Ok(VerifyRecipe::Present);
    }
    let history = history.clone()?;
    history.fetched()?;
    let at = |rev: &str| {
        file_at_ref(repo, rev, path)
            .map(|text| text.is_some())
            .map_err(|e| one_line(&e.to_string()))
    };
    // A recipe the branch deleted stays deleted in a merge of the base.
    if !at(&history.base_ref)? || at("HEAD")? {
        return Ok(VerifyRecipe::Missing);
    }
    Ok(match history.merge_base()? {
        Some(fork) if !at(&fork)? => VerifyRecipe::ArrivesWithBase,
        _ => VerifyRecipe::Missing,
    })
}

/// Which files are the review pipeline's.
pub(super) struct PipelineFiles {
    pattern: Result<Regex, String>,
}

impl PipelineFiles {
    pub(super) fn new(pattern: &str) -> Self {
        let pattern = Regex::new(pattern)
            .map_err(|e| format!("the pattern for the review pipeline's files is invalid: {e}"));
        Self { pattern }
    }

    /// Those of `files`, which changed between `from` and `to`, in the same order. The repo's
    /// `verify.toml` comes last, and counts only when its `[review]` table changed, which picks
    /// reviewers (#4082).
    fn among(
        &self,
        repo: &Path,
        files: &[String],
        from: &str,
        to: &str,
    ) -> Result<Vec<String>, String> {
        let pattern = self.pattern.as_ref().map_err(Clone::clone)?;
        let mut found: Vec<String> = files
            .iter()
            .filter(|f| pattern.is_match(f))
            .cloned()
            .collect();
        if files.iter().any(|f| f == VERIFY_CONFIG_PATH) && review_table_changed(repo, from, to) {
            found.push(VERIFY_CONFIG_PATH.to_string());
        }
        Ok(found)
    }
}

/// Whether the `[review]` table of `verify.toml` differs between the two commits. A file that is
/// missing has an empty one. One that can't be read counts as changed.
fn review_table_changed(repo: &Path, from: &str, to: &str) -> bool {
    let table = |rev: &str| -> Option<Value> {
        let text = file_at_ref(repo, rev, VERIFY_CONFIG_PATH).ok()?;
        let mut file: Table = text.unwrap_or_default().parse().ok()?;
        let review = file.remove("review");
        Some(review.unwrap_or_else(|| Value::Table(Table::new())))
    };
    match (table(from), table(to)) {
        (Some(old), Some(new)) => old != new,
        _ => true,
    }
}

/// The PR's branch and its base, in a checkout.
pub(super) struct History<'a> {
    repo: &'a Path,
    head: &'a str,
    /// `origin/BASE`.
    base_ref: String,
    base_fetch: &'a Read,
    pipeline: &'a PipelineFiles,
}

/// A merge commit on the branch's own line.
struct Merge<'a> {
    commit: &'a str,
    parents: Vec<&'a str>,
}

/// What came after a commit.
pub(super) struct Since {
    covers: CoversHead,
    /// The newest merge of the base with review-pipeline files changed by hand.
    pipeline_merge: Option<PipelineMerge>,
}

struct PipelineMerge {
    commit: String,
    files: Vec<String>,
}

impl From<CoversHead> for Since {
    fn from(covers: CoversHead) -> Self {
        Self {
            covers,
            pipeline_merge: None,
        }
    }
}

impl From<Since> for CoversHead {
    fn from(since: Since) -> Self {
        since.covers
    }
}

/// A test the PR removes or flips.
pub(super) struct GoneTest {
    pub(super) file: String,
    pub(super) name: String,
}

/// What git makes of two commits.
struct Merged {
    tree: String,
    /// The files git couldn't merge by itself; `None` for a clean merge.
    conflicts: Option<Vec<String>>,
}

impl<'a> History<'a> {
    pub(super) fn new(
        repo: &'a Path,
        pr: &'a Pr,
        base_fetch: &'a Read,
        pipeline: &'a PipelineFiles,
    ) -> Self {
        Self {
            repo,
            head: &pr.head,
            base_ref: format!("origin/{}", pr.base),
            base_fetch,
            pipeline,
        }
    }

    /// An error when the base couldn't be fetched: what the checkout has of it may be old.
    fn fetched(&self) -> Result<(), String> {
        match self.base_fetch.exit {
            0 => Ok(()),
            _ => Err(format!(
                "{FETCH_FAILED}{}: {}",
                self.base_ref,
                self.base_fetch.failure()
            )),
        }
    }

    fn merge_base(&self) -> Result<Option<String>, String> {
        let (code, out, err) = git_run(self.repo, &["merge-base", "HEAD", &self.base_ref]);
        match code {
            Some(0) => Ok(Some(out.trim().to_string())),
            Some(1) => Ok(None),
            code => Err(git_failure(&["merge-base"], code, &err)),
        }
    }

    /// What came after `commit`, the one that `what`, a review or a person's answer, is about.
    pub(super) fn since(&self, what: &str, commit: Option<&str>) -> Result<Since, String> {
        let head = short(self.head);
        let Some(commit) = commit else {
            return Err(format!(
                "the {what} has no commit id, so the head {head} can't be checked against it"
            ));
        };
        if commit == self.head {
            return Ok(CoversHead::Exact.into());
        }
        self.fetched()?;
        let not_here = || {
            format!(
                "the {what}'s commit {} is not in this checkout, so the head {head} can't be \
                 checked against it",
                short(commit)
            )
        };
        if !is_sha(commit) {
            return Err(not_here());
        }
        let resolved = git_run(
            self.repo,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{commit}^{{commit}}"),
            ],
        );
        let (Some(0), from, _) = resolved else {
            return Err(not_here());
        };
        self.after(from.trim()).map_err(|failure| match failure {
            Failure::List(why) => {
                format!("could not list commits {}..{head}: {why}", short(commit))
            }
            Failure::Named(message) => message,
        })
    }

    fn after(&self, from: &str) -> Result<Since, Failure> {
        let ancestor = |commit: &str, of: &str| {
            is_ancestor(self.repo, commit, of).map_err(|e| Failure::List(one_line(&e)))
        };
        if !ancestor(from, self.head)? {
            return Ok(CoversHead::NotAnAncestor.into());
        }
        let range = format!("{from}..{}", self.head);
        let list = git(
            self.repo,
            &["rev-list", "--first-parent", "--parents", &range],
        )
        .map_err(Failure::List)?;
        let mut merges = Vec::new();
        for line in list.lines() {
            let mut ids = line.split_whitespace();
            let commit = ids.next().unwrap_or_default();
            let parents: Vec<&str> = ids.collect();
            if parents.len() < 2 {
                return self.new_commits(from, &range);
            }
            for parent in &parents[1..] {
                if !ancestor(parent, &self.base_ref)? {
                    return self.new_commits(from, &range);
                }
            }
            merges.push(Merge { commit, parents });
        }
        // `from` must be on the branch's own line, not only merged into it.
        if merges.last().is_none_or(|oldest| oldest.parents[0] != from) {
            return self.new_commits(from, &range);
        }
        self.hand_changes(&merges).map_err(Failure::Named)
    }

    fn new_commits(&self, from: &str, range: &str) -> Result<Since, Failure> {
        let count = git(self.repo, &["rev-list", "--count", range]).map_err(Failure::List)?;
        let count = count
            .trim()
            .parse::<u64>()
            .map_err(|_| Failure::List("git printed no count".to_string()))?;
        let files = self.own_files(range).map_err(|why| {
            Failure::Named(format!(
                "could not list the files changed since the last review ({}..{}): {why}",
                short(from),
                short(self.head)
            ))
        })?;
        let pipeline_files = self
            .pipeline
            .among(self.repo, &files, from, self.head)
            .map_err(Failure::Named)?;
        Ok(CoversHead::NewCommits {
            count,
            pipeline_files,
        }
        .into())
    }

    /// The files the PR's own commits in `range` change, newest commit first. A diff of the two
    /// ends would also list what a merge of the base brought in.
    fn own_files(&self, range: &str) -> Result<Vec<String>, String> {
        let commits = git(
            self.repo,
            &[
                "rev-list",
                "--no-merges",
                range,
                &format!("^{}", self.base_ref),
            ],
        )?;
        let args = [
            "diff-tree",
            "--stdin",
            "--no-commit-id",
            "--name-only",
            "-r",
            "--no-renames",
        ];
        let out = git_with_stdin(self.repo, &args, &commits)?;
        Ok(out.lines().map(str::to_string).collect())
    }

    /// Whether each merge, newest first, is what git makes of its two parents, and the files that
    /// are different in one that isn't.
    fn hand_changes(&self, merges: &[Merge]) -> Result<Since, String> {
        let mut by_hand = false;
        let mut files: Vec<String> = Vec::new();
        let mut pipeline_files: Vec<String> = Vec::new();
        let mut pipeline_merge = None;
        for merge in merges {
            let id = short(merge.commit);
            let untold = |why: String| format!("{HAND_CHANGES_UNKNOWN}in the merge {id} ({why})");
            let [ours, theirs] = merge.parents[..] else {
                return Err(untold(format!("{id} is not a merge of two commits")));
            };
            let tree = git(
                self.repo,
                &["rev-parse", &format!("{}^{{tree}}", merge.commit)],
            )
            .map_err(|e| format!("could not read the tree of {id}: {e}"))?;
            let tree = tree.trim();
            let merged = self.merge_tree(ours, theirs).map_err(|why| {
                if by_hand {
                    untold(why)
                } else {
                    format!(
                        "{MERGE_NOT_REDONE}{id} to check it (this needs git 2.38 or \
                         later): {why}"
                    )
                }
            })?;
            if merged.conflicts.is_none() && merged.tree == tree {
                continue;
            }
            by_hand = true;
            let args = [
                "diff-tree",
                "-r",
                "-z",
                "--no-renames",
                "--name-only",
                &merged.tree,
                tree,
            ];
            let changed = git(self.repo, &args).map_err(untold)?;
            let mut of_merge = names(&changed);
            of_merge.extend(merged.conflicts.unwrap_or_default());
            of_merge.sort_unstable();
            of_merge.dedup();
            let of_pipeline = self
                .pipeline
                .among(self.repo, &of_merge, ours, merge.commit)?;
            if pipeline_merge.is_none() && !of_pipeline.is_empty() {
                pipeline_merge = Some(PipelineMerge {
                    commit: merge.commit.to_string(),
                    files: of_pipeline.clone(),
                });
            }
            add_new(&mut files, of_merge);
            add_new(&mut pipeline_files, of_pipeline);
        }
        let covers = if by_hand {
            CoversHead::HandChangedBaseMerges {
                files,
                pipeline_files,
            }
        } else {
            CoversHead::PlainBaseMerges
        };
        Ok(Since {
            covers,
            pipeline_merge,
        })
    }

    fn merge_tree(&self, ours: &str, theirs: &str) -> Result<Merged, String> {
        let args = [
            "merge-tree",
            "--write-tree",
            "-z",
            "--name-only",
            "--no-messages",
            ours,
            theirs,
        ];
        let (code, out, err) = git_run(self.repo, &args);
        let mut entries = names(&out).into_iter();
        let tree = entries.next().unwrap_or_default();
        let is_tree = tree.len() >= 40 && tree.bytes().all(|b| b.is_ascii_hexdigit());
        let conflicts = match code {
            Some(0) if is_tree => None,
            Some(1) if is_tree => {
                let mut files: Vec<String> = entries.collect();
                files.sort_unstable();
                files.dedup();
                Some(files)
            }
            code => return Err(git_failure(&["merge-tree"], code, &err)),
        };
        Ok(Merged { tree, conflicts })
    }

    /// Why a sign-off of the review pipeline's changes at `commit` doesn't cover the head: it covers
    /// `commit` itself and merges of the base after it, unless one of them has a review-pipeline
    /// file that was changed by hand (#3846). `None` when it does.
    pub(super) fn sign_off_gap(
        &self,
        commit: &str,
        since: &Result<Since, String>,
    ) -> Option<String> {
        let (signed, head) = (short(commit), short(self.head));
        let base = self.base_ref.trim_start_matches("origin/");
        match since {
            Ok(since) if since.covers.covers_head() => None,
            Ok(since) => match &since.covers {
                CoversHead::HandChangedBaseMerges { .. } => {
                    let merge = since.pipeline_merge.as_ref()?;
                    let files: Vec<&str> = merge.files.iter().take(5).map(String::as_str).collect();
                    Some(format!(
                        "the merge of {base} ({}) changed review-pipeline files by hand ({}), \
                         which the sign-off for {signed} doesn't cover",
                        short(&merge.commit),
                        files.join(", ")
                    ))
                }
                _ => Some(format!(
                    "the sign-off was given for {signed}, and head {head} has more than merges of \
                     {base} since then"
                )),
            },
            Err(_) if self.base_fetch.exit != 0 => Some(format!(
                "{FETCH_FAILED}{} to check the head against the sign-off: {}",
                self.base_ref,
                self.base_fetch.failure()
            )),
            Err(why)
                if why.starts_with(MERGE_NOT_REDONE) || why.starts_with(HAND_CHANGES_UNKNOWN) =>
            {
                Some(format!(
                    "{why}, so the sign-off for {signed} may not cover it"
                ))
            }
            Err(why) => Some(why.clone()),
        }
    }

    /// The tests the PR removes or flips, by the base's patterns.
    pub(super) fn gone_tests(&self) -> Result<Vec<GoneTest>, String> {
        self.fetched()?;
        let report = removed_tests(self.repo, &self.base_ref, "HEAD", Some(&self.base_ref))?;
        let removed = report.removed.into_iter().map(|t| GoneTest {
            file: t.file,
            name: t.name,
        });
        let flipped = report.flipped.into_iter().map(|t| GoneTest {
            file: t.file,
            name: t.old_name,
        });
        Ok(removed.chain(flipped).collect())
    }

    /// Whether `file` differs between `commit` and the head; `None` when git can't tell.
    pub(super) fn file_changed_since(&self, commit: &str, file: &str) -> Option<bool> {
        let path = format!(":(top,literal){file}");
        let args = ["diff", "--quiet", commit, "HEAD", "--", &path];
        match git_run(self.repo, &args).0 {
            Some(0) => Some(false),
            Some(1) => Some(true),
            _ => None,
        }
    }

    /// Which of the accepted findings hold at the head.
    pub(super) fn accepted_findings(&self, records: &[FindingAcceptance]) -> FindingsState {
        state_at(self.repo, self.head, records)
    }

    /// The diff of `files` from `commit` to the head, cut after [`MAX_DIFF`] characters.
    pub(super) fn diff_since(&self, commit: &str, files: &[String]) -> Result<String, String> {
        let paths = files.iter().map(|file| format!(":(top,literal){file}"));
        let paths: Vec<String> = paths.collect();
        let mut args = vec![
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-renames",
            commit,
            self.head,
            "--",
        ];
        args.extend(paths.iter().map(String::as_str));
        let diff = git(self.repo, &args)?;
        let diff = diff.trim_end();
        let shown = prefix_chars(diff, MAX_DIFF);
        if shown.len() == diff.len() {
            return Ok(shown);
        }
        Ok(format!(
            "{shown}\n[cut: only the first {MAX_DIFF} characters of the diff are shown]"
        ))
    }

    /// The PR's head.
    pub(super) fn head(&self) -> &str {
        self.head
    }

    /// The review-pipeline files the whole PR changes.
    pub(super) fn pr_pipeline_files(&self) -> Result<Vec<String>, String> {
        self.fetched()?;
        let range = format!("{}...HEAD", self.base_ref);
        let args = ["diff", "-z", "--no-renames", "--name-only", &range];
        let changed = git(self.repo, &args)
            .map_err(|e| format!("could not list the files the PR changes: {e}"))?;
        let fork = self.merge_base()?.unwrap_or_default();
        self.pipeline
            .among(self.repo, &names(&changed), &fork, "HEAD")
    }

    /// Where the base stands to the branch.
    pub(super) fn base(&self) -> Result<Base, String> {
        self.fetched()?;
        if is_ancestor(self.repo, &self.base_ref, "HEAD").map_err(|e| one_line(&e))? {
            return Ok(Base::Contained);
        }
        let merged = self.merge_tree("HEAD", &self.base_ref).map_err(|why| {
            format!(
                "could not tell whether {} merges cleanly (this needs git 2.38 or later): {why}",
                self.base_ref
            )
        })?;
        Ok(match merged.conflicts {
            None => Base::Behind,
            Some(files) => Base::Conflicts { files },
        })
    }

    /// Whether `[ci] runs_on_prs = false` on the base says that the repo's PRs run no CI (#3812).
    /// The PR's own copy never counts. An error means that the setting can't be told.
    pub(super) fn runs_no_ci(&self) -> Result<bool, String> {
        self.fetched()?;
        let text = file_at_ref(self.repo, &self.base_ref, PIPELINE_TOML)
            .map_err(|e| one_line(&e.to_string()))?;
        let file = text.unwrap_or_default().parse::<Table>().map_err(|e| {
            format!(
                "{PIPELINE_TOML} on {} can't be read: {}",
                self.base_ref,
                one_line(&e.to_string())
            )
        })?;
        let value = |key: &str| file.get("ci").and_then(|ci| ci.get(key));
        let (key, value) = match (value(RUNS_ON_PRS), value(PR_CHECKS)) {
            (None, None) => return Ok(false),
            (Some(value), None) => (RUNS_ON_PRS, value),
            (None, Some(value)) => (PR_CHECKS, value),
            (Some(_), Some(_)) => {
                return Err(format!(
                    "{PIPELINE_TOML} on {} has both [ci] {PR_CHECKS} and [ci] {RUNS_ON_PRS}, one \
                     setting under its old and its new name",
                    self.base_ref
                ))
            }
        };
        match value.as_bool() {
            Some(runs) => Ok(!runs),
            None => Err(format!(
                "[ci] {key} in {PIPELINE_TOML} on {} must be true or false, got {value}",
                self.base_ref
            )),
        }
    }
}

/// Adds those of `more` that `list` doesn't have yet.
fn add_new(list: &mut Vec<String>, more: Vec<String>) {
    for file in more {
        if !list.contains(&file) {
            list.push(file);
        }
    }
}

/// Why it can't be told what came after a commit.
enum Failure {
    /// The commits couldn't be listed.
    List(String),
    /// The whole message.
    Named(String),
}

/// What `git` prints.
fn git(repo: &Path, args: &[&str]) -> Result<String, String> {
    match git_run(repo, args) {
        (Some(0), out, _) => Ok(out),
        (code, _, err) => Err(git_failure(args, code, &err)),
    }
}

fn git_failure(args: &[&str], code: Option<i32>, err: &str) -> String {
    let command = args.first().unwrap_or(&"");
    let how = match code {
        Some(code) => format!("git {command} exited {code}"),
        None => format!("git {command} did not finish"),
    };
    match one_line(err) {
        err if err.is_empty() => how,
        err => format!("{how}: {err}"),
    }
}

/// [`git`] with `input` as its stdin.
fn git_with_stdin(repo: &Path, args: &[&str], input: &str) -> Result<String, String> {
    let mut child = Command::new("git")
        .args(args)
        .current_dir(repo)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not run git: {e}"))?;
    let stdin = child.stdin.take();
    // Written beside the read: git prints while it reads, so a long list would fill both pipes.
    let out = std::thread::scope(|scope| {
        scope.spawn(move || {
            if let Some(mut stdin) = stdin {
                // git's exit status tells when it stopped reading.
                let _ = stdin.write_all(input.as_bytes());
            }
        });
        child.wait_with_output()
    })
    .map_err(|e| format!("could not run git: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(git_failure(args, out.status.code(), &err));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The names in a NUL-separated list. A line break in one becomes `?`, so each stays on a line.
fn names(list: &str) -> Vec<String> {
    list.split('\0')
        .filter(|name| !name.is_empty())
        .map(|name| name.replace('\n', "?"))
        .collect()
}
