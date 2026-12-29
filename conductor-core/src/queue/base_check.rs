//! Bringing the new base into the next PRs (#3934): conductor's side of the follow-up checks
//! ([`super::follow_up`]).
//!
//! When the queue sees a merge into a base (its own merge run completing, or an item's PR merged
//! outside the queue), every other `approved` or `prepared` item on that repo and base gets a
//! base check before its turn ([`queue_checks_of`]). So does a new head of `origin/<base>` that
//! the runner reads about once a minute for each base with `prepared` items, one
//! [`remote_head`] per base (#4218): a direct push or a PR merged by hand. The check
//! ([`check_base`]) merges the new `origin/<base>` into the item's PR branch, runs the build
//! `verify.toml` chooses ([`build_plan`]) and pushes a clean result; a `prepared` item stays
//! `prepared`. A conflict or a failed build resets the merge; the check tells the two apart
//! ([`CheckOutcome::Conflicted`] with the files, [`CheckOutcome::Failed`] with the compiler
//! errors). A `prepared` item then goes back to `preparing`, where a new `prepare-merge` run
//! resolves the conflict or fixes the build with no person, unless it was sent back too often in
//! a row. Any other item that conflicts keeps its place with a base-conflict mark and the files
//! (#4143): its own merge run (`verify-and-merge`, or `prepare-merge` in a `merge-prepared` repo)
//! resolves the conflict at its turn, with no person, and its dependents wait as before. Any
//! other item whose build fails parks from the merge lane with the compiler errors, so its merge
//! run never starts. An item sent back, or retried from a park in the merge lane, isn't checked
//! again until its `prepare-merge` run completes: the conflict is that run's to resolve.
//!
//! The checks make no agent calls and take no usage admission and no pool place. They run one at
//! a time on a thread ([`ThreadCheck`]), only while no merge is going on that base, and the base's
//! next merge waits for them ([`super::runkon::passes`]).
//!
//! The check's hold on the base is the runner's alone: the pools don't show it. So a merge whose
//! gate a person answers while a check runs continues alongside it. They work in different
//! worktrees, and when that merge completes, the items on its base are checked again, the one in
//! flight included, so none is left judged against the old base.
//!
//! A check that couldn't be carried out (a fetch, the build's launch or the push failed) parks
//! nothing and is reported as the runner's error.
//!
//! In a repo with `merge-prepared`, an item's `prepare-merge` waits while a check is pending on
//! its base, because both work in the item's worktree.
//!
//! The checks and the heads read of `origin` live in the runner's memory: a restart drops the
//! pending checks, and `verify-and-merge` or `merge-prepared` still brings the base in at the
//! item's turn.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use super::after::{conflict_reason, fetch_base, merge_base_checked, push_head, MergeTry};
use super::follow_up::{CheckOutcome, FollowUps, PendingCheck};
use super::QueueItem;
use crate::error::{ConductorError, Result};
use crate::pipeline::verify_config::{
    load_verify_config, shell_quote, PrebuildSettings, VerifyConfig, VERIFY_CONFIG_PATH,
};
use crate::worktree::Worktree;

/// The build log's name, in the worktree's git directory (never tracked).
const BUILD_LOG: &str = "queue-base-check.log";
/// The most lines of build errors a park reason carries (verify.sh's `first_errors`).
const ERROR_LINES: usize = 60;
/// Lines kept after each error line.
const ERROR_CONTEXT: usize = 10;
/// Lines of the log's tail used when no line looks like an error.
const TAIL_LINES: usize = 30;

/// The lane an item merges in: its repo and base. A merge into a base checks the other items of
/// the same lane.
pub(crate) fn lane_key(item: &QueueItem) -> String {
    lane_of(&item.repo_id, &item.base_branch)
}

/// The lane of repo `repo_id` and base `base`.
pub(crate) fn lane_of(repo_id: &str, base: &str) -> String {
    format!("{repo_id}\0{base}")
}

/// Queue a base check in `follow_ups` for each of `items` that is `approved` or `prepared` on the
/// base `merged` just merged into.
pub(super) fn queue_checks_of(
    follow_ups: &mut FollowUps,
    items: Vec<QueueItem>,
    merged: &QueueItem,
) {
    queue_checks_in_lane(
        follow_ups,
        items,
        &merged.repo_id,
        &merged.base_branch,
        Some(&merged.id),
        &format!("{} merged into {}", merged.label(), merged.base_branch),
    );
}

/// Queue a base check in `follow_ups` for each of `items` that is `approved` or `prepared` on
/// repo `repo_id` and base `base`, in queue order, but `except`. `cause` says for the log why the
/// base is new: a merge, or a new head of `origin/<base>` (#4218).
pub(super) fn queue_checks_in_lane(
    follow_ups: &mut FollowUps,
    items: Vec<QueueItem>,
    repo_id: &str,
    base: &str,
    except: Option<&str>,
    cause: &str,
) {
    let later: Vec<QueueItem> = items
        .into_iter()
        .filter(|i| {
            Some(i.id.as_str()) != except
                && i.state.awaits_merge()
                && i.repo_id == repo_id
                && i.base_branch == base
        })
        .collect();
    if later.is_empty() {
        return;
    }
    tracing::info!(
        "queue runner: {cause}: bringing it into {} before their turn",
        later
            .iter()
            .map(QueueItem::label)
            .collect::<Vec<_>>()
            .join(", ")
    );
    follow_ups.on_finished(&lane_of(repo_id, base), later.into_iter().map(|i| i.id));
}

/// The head of `base` on the `origin` of the checkout `dir`, by `git ls-remote` (#4218). `None`
/// when `origin` has no such branch.
pub fn remote_head(dir: &Path, base: &str) -> Result<Option<String>> {
    let reference = format!("refs/heads/{base}");
    let mut cmd = crate::git::git_in(dir);
    cmd.args(["ls-remote", "origin", reference.as_str()]);
    // A stalled origin must not stall the runner that reads it: a transfer slower than 1 byte/s
    // for the whole timeout aborts, and the read gives up after the timeout whatever the transport.
    cmd.env("GIT_HTTP_LOW_SPEED_LIMIT", "1");
    cmd.env(
        "GIT_HTTP_LOW_SPEED_TIME",
        REMOTE_HEAD_TIMEOUT.as_secs().to_string(),
    );
    let stdout = run_with_timeout(cmd, REMOTE_HEAD_TIMEOUT).map_err(|e| {
        ConductorError::Git(crate::error::SubprocessFailure::from_message(
            "git ls-remote",
            format!("origin {reference}: {e}"),
        ))
    })?;
    let text = String::from_utf8_lossy(&stdout);
    Ok(text.lines().find_map(|line| {
        let (sha, name) = line.split_once('\t')?;
        (name.trim() == reference).then(|| sha.trim().to_string())
    }))
}

/// How long [`remote_head`] waits for `origin`.
const REMOTE_HEAD_TIMEOUT: Duration = Duration::from_secs(20);

/// Run `cmd`, returning its stdout, or an error when it fails or outlives `timeout` (it is killed).
fn run_with_timeout(cmd: Command, timeout: Duration) -> std::result::Result<Vec<u8>, String> {
    let (status, stdout, stderr) = run_output_with_timeout(cmd, timeout)?;
    if status.success() {
        Ok(stdout)
    } else {
        let stderr = String::from_utf8_lossy(&stderr);
        let stderr = stderr.trim();
        Err(if stderr.is_empty() {
            status.to_string()
        } else {
            format!("{status}: {stderr}")
        })
    }
}

/// Run `cmd`, returning how it exited, its stdout and its stderr, or an error when it can't start
/// or outlives `timeout` (it is killed).
pub(crate) fn run_output_with_timeout(
    mut cmd: Command,
    timeout: Duration,
) -> std::result::Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>), String> {
    use std::io::Read;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut out = child.stdout.take().expect("stdout is piped");
    let mut err = child.stderr.take().expect("stderr is piped");
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out.read_to_end(&mut buf);
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = err.read_to_end(&mut buf);
        buf
    });
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(status) => break status,
            None if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("timed out after {}s", timeout.as_secs()));
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    Ok((status, stdout, stderr))
}

/// The reason an item parks with whose check failed with `reason`.
pub(super) fn park_reason(base: &str, reason: &str) -> String {
    format!("after a merge into {base}: {reason}")
}

/// `error`, the reason a merge-lane run failed, with a note naming the files of the base conflict
/// `mark` that run was to resolve (#4143):
/// `<error>; before its turn, merging origin/<base> conflicted in a, b`. `error` as it is when
/// there is no mark.
pub(crate) fn with_base_conflict_note(
    error: &str,
    base: &str,
    mark: Option<&runkon_queue::BaseConflict>,
) -> String {
    match mark {
        Some(mark) if !mark.files.is_empty() => format!(
            "{error}; before its turn, merging origin/{base} conflicted in {}",
            mark.files.join(", ")
        ),
        _ => error.to_string(),
    }
}

/// A base check running on its own thread, which touches no database.
pub struct ThreadCheck {
    rx: mpsc::Receiver<CheckOutcome>,
}

impl ThreadCheck {
    /// Start [`check_base`] for `item`'s PR branch in `worktree`.
    pub fn spawn(item: &QueueItem, worktree: &Worktree) -> Result<Self> {
        let (tx, rx) = mpsc::channel();
        let dir = PathBuf::from(&worktree.path);
        let base = item.base_branch.clone();
        let branch = worktree.branch.clone();
        std::thread::Builder::new()
            .name("queue-base-check".to_string())
            .spawn(move || {
                let _ = tx.send(check_base(&dir, &base, &branch));
            })
            .map_err(ConductorError::Io)?;
        Ok(Self { rx })
    }
}

impl PendingCheck for ThreadCheck {
    fn poll(&mut self) -> Option<CheckOutcome> {
        match self.rx.try_recv() {
            Ok(outcome) => Some(outcome),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(CheckOutcome::Errored(
                "the check ended without a result".to_string(),
            )),
        }
    }
}

/// The build a base check runs, from the worktree's `verify.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildPlan {
    /// No `verify.toml`, or command mode with no `build`: the merge is pushed with no build.
    None,
    /// Command mode: `[commands] build`, run with `bash -c` from the worktree root.
    Command(String),
    /// Cargo mode: `cargo test --workspace --no-run`, after `[prebuild]`, with `[features]` as
    /// `--features <crate>/<feature>`.
    Cargo {
        prebuild: Option<PrebuildSettings>,
        features: Vec<String>,
    },
}

/// The build for `config` (`None`: no `verify.toml`), as verify.sh chooses it.
pub fn build_plan(config: Option<&VerifyConfig>) -> BuildPlan {
    let Some(config) = config.filter(|c| !c.config_file.is_empty()) else {
        return BuildPlan::None;
    };
    match &config.commands {
        Some(commands) if commands.build.trim().is_empty() => BuildPlan::None,
        Some(commands) => BuildPlan::Command(commands.build.clone()),
        None => BuildPlan::Cargo {
            prebuild: (!config.prebuild.command.trim().is_empty()).then(|| config.prebuild.clone()),
            features: config
                .features
                .iter()
                .flat_map(|list| list.values.iter().map(|f| format!("{}/{f}", list.key)))
                .collect(),
        },
    }
}

/// The cargo arguments of a cargo-mode build. `excluded` are crates whose pre-built input is
/// missing, which verify.sh skips too.
fn cargo_args(features: &[String], excluded: &[String]) -> Vec<String> {
    let mut args: Vec<String> = ["test", "--workspace", "--no-run"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    for c in excluded {
        args.push("--exclude".to_string());
        args.push(c.clone());
    }
    if !features.is_empty() {
        args.push("--features".to_string());
        args.push(features.join(","));
    }
    args
}

/// Merge the new `origin/<base>` into `branch`, checked out in `dir`, build it and push it.
///
/// - Skipped when the local head isn't the PR's head or the worktree has uncommitted changes:
///   nothing to judge, and nobody's work is touched.
/// - Errored when git or the build can't be run, including a fetch or a push that fails. A merge
///   already made is reset.
/// - Passed with nothing done when the branch already has the base.
/// - Conflicted on a conflict (aborted, with the files). Nothing is pushed.
/// - Failed on a failed build (the merge is reset, with the first compiler errors). Nothing is
///   pushed.
/// - Failed also when a merge that wasn't pushed can't be reset, so it is never merged as is.
/// - Passed once the merge is built and pushed.
pub fn check_base(dir: &Path, base: &str, branch: &str) -> CheckOutcome {
    use crate::git::{check_output, git_in};

    let remote = format!("origin/{base}");
    if let Err(e) = fetch_base(dir, base) {
        return CheckOutcome::Errored(format!("couldn't fetch {remote}: {e}"));
    }
    let refspec = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
    if let Err(e) = check_output(git_in(dir).args(["fetch", "origin", refspec.as_str()])) {
        return CheckOutcome::Errored(format!("couldn't fetch origin/{branch}: {e}"));
    }
    let head = match rev_parse(dir, "HEAD") {
        Ok(h) => h,
        Err(e) => return CheckOutcome::Errored(e),
    };
    match rev_parse(dir, &format!("refs/remotes/origin/{branch}")) {
        Ok(pr_head) if pr_head == head => {}
        Ok(_) => {
            return CheckOutcome::Skipped(format!(
                "the worktree's head differs from origin/{branch}; verify-and-merge brings \
                 {remote} in at its turn"
            ))
        }
        Err(e) => return CheckOutcome::Errored(e),
    }
    match crate::git::is_clean(dir) {
        Ok(true) => {}
        Ok(false) => {
            return CheckOutcome::Skipped("the worktree has uncommitted changes".to_string())
        }
        Err(e) => return CheckOutcome::Errored(format!("reading the worktree's status: {e}")),
    }
    match merge_base_checked(dir, base) {
        Ok(MergeTry::UpToDate) => {
            return CheckOutcome::Passed {
                note: Some(format!("already has {remote}")),
            }
        }
        Ok(MergeTry::Merged) => {}
        // The conflict, with its files; the merge was aborted.
        Ok(MergeTry::Conflicts(files)) => {
            let reason = conflict_reason(base, &files);
            return CheckOutcome::Conflicted { files, reason };
        }
        // A merge that failed with no conflicted file.
        Err(ConductorError::InvalidInput(message)) => return CheckOutcome::Failed(message),
        Err(e) => return CheckOutcome::Errored(format!("merging {remote}: {e}")),
    }
    // Reset to the recorded head, not ORIG_HEAD, which a pre-build's git command could move.
    let undo = |outcome: CheckOutcome| -> CheckOutcome {
        match check_output(git_in(dir).args(["reset", "--hard", head.as_str()])) {
            Ok(_) => outcome,
            Err(e) => {
                let why = match outcome {
                    CheckOutcome::Failed(why) | CheckOutcome::Errored(why) => why,
                    other => format!("{other:?}"),
                };
                CheckOutcome::Failed(format!(
                    "{why}\nresetting the merge of {remote} then failed, so the unpushed merge is \
                     still in {}: {e}",
                    dir.display()
                ))
            }
        }
    };

    // Read after the merge: the base may change the build.
    let config = match load_verify_config(&dir.join(VERIFY_CONFIG_PATH), VERIFY_CONFIG_PATH) {
        Ok(c) => c,
        Err(e) => {
            return undo(CheckOutcome::Failed(format!(
                "after merging {remote}, {VERIFY_CONFIG_PATH} can't be read: {e}"
            )))
        }
    };
    let plan = build_plan(Some(&config));
    let built = match &plan {
        BuildPlan::None => None,
        _ => match run_build(dir, &plan) {
            Ok(b) => Some(b),
            Err(e) => {
                return undo(CheckOutcome::Errored(format!(
                    "couldn't run the build after merging {remote}: {e}"
                )))
            }
        },
    };
    if let Some(Build {
        ok: false,
        command,
        log,
    }) = &built
    {
        return undo(CheckOutcome::Failed(format!(
            "the build (`{command}`) fails after merging {remote}:\n{}",
            first_errors(log)
        )));
    }
    if let Err(e) = push_head(dir) {
        return undo(CheckOutcome::Errored(format!(
            "couldn't push the merge of {remote}: {e}"
        )));
    }
    let note = match built {
        Some(b) => format!("merged {remote}, built (`{}`) and pushed", b.command),
        None => format!("merged {remote} and pushed; no build is configured"),
    };
    CheckOutcome::Passed { note: Some(note) }
}

fn rev_parse(dir: &Path, rev: &str) -> std::result::Result<String, String> {
    crate::git::check_output(crate::git::git_in(dir).args(["rev-parse", "--verify", rev]))
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .map_err(|e| format!("resolving {rev}: {e}"))
}

/// What a build did.
struct Build {
    ok: bool,
    /// The command, for a person.
    command: String,
    /// Its output.
    log: String,
}

/// Run `plan`'s build in `dir`, its output to a log in the worktree's git directory.
fn run_build(dir: &Path, plan: &BuildPlan) -> std::result::Result<Build, String> {
    let git_dir =
        crate::git::check_output(crate::git::git_in(dir).args(["rev-parse", "--absolute-git-dir"]))
            .map_err(|e| format!("finding the git directory: {e}"))?;
    let log_path = PathBuf::from(String::from_utf8_lossy(&git_dir.stdout).trim()).join(BUILD_LOG);
    let log_error =
        |e: std::io::Error| format!("writing the build log {}: {e}", log_path.display());
    let log = File::create(&log_path).map_err(log_error)?;

    let (mut cmd, command) = match plan {
        BuildPlan::None => unreachable!("no build to run"),
        BuildPlan::Command(build) => {
            let mut cmd = Command::new("bash");
            cmd.args(["-c", build.as_str()]);
            (cmd, build.clone())
        }
        BuildPlan::Cargo { prebuild, features } => {
            let mut excluded = Vec::new();
            if let Some(pre) = prebuild {
                run_prebuild(dir, pre, &log).map_err(log_error)?;
                excluded = excluded_crates(dir, pre);
            }
            let args = cargo_args(features, &excluded);
            let mut cmd = Command::new("cargo");
            // Colour codes would hide the `error:` lines from `first_errors`.
            cmd.args(&args).env("CARGO_TERM_COLOR", "never");
            (cmd, format!("cargo {}", args.join(" ")))
        }
    };
    let status = cmd
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(log_error)?)
        .stderr(log)
        .status()
        .map_err(|e| format!("starting `{command}`: {e}"))?;
    let output = std::fs::read(&log_path)
        .map_err(|e| format!("reading the build log {}: {e}", log_path.display()))?;
    Ok(Build {
        ok: status.success(),
        command,
        log: String::from_utf8_lossy(&output).into_owned(),
    })
}

/// The crates a cargo-mode build leaves out: the `[prebuild]` ones when its `creates` path is
/// still missing.
fn excluded_crates(dir: &Path, pre: &PrebuildSettings) -> Vec<String> {
    if !pre.creates.is_empty() && !dir.join(&pre.creates).exists() {
        pre.crates.clone()
    } else {
        Vec::new()
    }
}

/// `[prebuild]` as verify.sh's `vc_run_prebuild` runs it: only when its `creates` path is
/// missing and its `requires_tool` is on `PATH`. Its failure is ignored: the crates that need it
/// are then left out of the build.
fn run_prebuild(dir: &Path, pre: &PrebuildSettings, log: &File) -> std::io::Result<()> {
    if !pre.creates.is_empty() && dir.join(&pre.creates).exists() {
        return Ok(());
    }
    if !pre.requires_tool.is_empty() {
        let on_path = Command::new("bash")
            .args([
                "-c",
                &format!(
                    "command -v {} >/dev/null 2>&1",
                    shell_quote(&pre.requires_tool)
                ),
            ])
            .status()
            .is_ok_and(|s| s.success());
        if !on_path {
            return Ok(());
        }
    }
    let _ = Command::new("bash")
        .args(["-c", pre.command.as_str()])
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log.try_clone()?)
        .status();
    Ok(())
}

/// verify.sh's `first_errors`: the lines from each `error:` / `error[E…]:` line with the ten
/// after it (groups apart joined by `--`, as `grep -A` prints them), at most 60 lines; else the
/// last 30 lines of the log.
pub fn first_errors(log: &str) -> String {
    let lines: Vec<&str> = log.lines().collect();
    let mut keep = vec![false; lines.len()];
    for (i, line) in lines.iter().enumerate() {
        if is_error_line(line) {
            let end = (i + ERROR_CONTEXT + 1).min(lines.len());
            keep[i..end].fill(true);
        }
    }
    let mut out: Vec<&str> = Vec::new();
    let mut last: Option<usize> = None;
    for (i, line) in lines.iter().enumerate().filter(|(i, _)| keep[*i]) {
        if last.is_some_and(|l| l + 1 != i) {
            out.push("--");
        }
        out.push(*line);
        last = Some(i);
    }
    if out.is_empty() {
        let start = lines.len().saturating_sub(TAIL_LINES);
        return lines[start..].join("\n");
    }
    out.truncate(ERROR_LINES);
    out.join("\n")
}

/// The first line of `text` that [`first_errors`] counts as an error (`^error(\[E[0-9]+\])?:`),
/// without its trailing whitespace (#4513).
pub(crate) fn first_error_line(text: &str) -> Option<&str> {
    text.lines()
        .find(|line| is_error_line(line))
        .map(str::trim_end)
}

/// `^error(\[E[0-9]+\])?:`
fn is_error_line(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("error") else {
        return false;
    };
    if rest.starts_with(':') {
        return true;
    }
    let Some(code) = rest.strip_prefix("[E") else {
        return false;
    };
    let Some((digits, after)) = code.split_once(']') else {
        return false;
    };
    !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) && after.starts_with(':')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::verify_config::parse_verify_config;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn configure(dir: &Path) {
        git(dir, &["config", "user.name", "t"]);
        git(dir, &["config", "user.email", "t@example.com"]);
        git(dir, &["config", "commit.gpgsign", "false"]);
    }

    fn commit(dir: &Path, path: &str, content: &str, message: &str) {
        let file = dir.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, content).unwrap();
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "-m", message]);
    }

    /// A bare `origin` with `main` and `feat`, a `seed` clone that moves `main`, and the item's
    /// worktree `work` on `feat`.
    struct Repos {
        _tmp: tempfile::TempDir,
        origin: PathBuf,
        seed: PathBuf,
        work: PathBuf,
    }

    impl Repos {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let origin = tmp.path().join("origin.git");
            let seed = tmp.path().join("seed");
            let work = tmp.path().join("work");
            std::fs::create_dir_all(&origin).unwrap();
            std::fs::create_dir_all(&seed).unwrap();
            git(&origin, &["init", "-q", "--bare"]);
            git(&origin, &["symbolic-ref", "HEAD", "refs/heads/main"]);
            git(&seed, &["init", "-q"]);
            configure(&seed);
            commit(&seed, "a.txt", "a\n", "base");
            git(&seed, &["branch", "-M", "main"]);
            git(
                &seed,
                &["remote", "add", "origin", origin.to_str().unwrap()],
            );
            git(&seed, &["push", "-q", "origin", "main"]);
            git(&seed, &["checkout", "-q", "-b", "feat"]);
            commit(&seed, "f.txt", "feature\n", "feature");
            git(&seed, &["push", "-q", "origin", "feat"]);
            git(&seed, &["checkout", "-q", "main"]);
            git(
                tmp.path(),
                &["clone", "-q", origin.to_str().unwrap(), "work"],
            );
            configure(&work);
            git(&work, &["checkout", "-q", "feat"]);
            Repos {
                _tmp: tmp,
                origin,
                seed,
                work,
            }
        }

        /// Another PR merges into `main`.
        fn advance_base(&self, path: &str, content: &str) {
            git(&self.seed, &["checkout", "-q", "main"]);
            commit(&self.seed, path, content, "another PR");
            git(&self.seed, &["push", "-q", "origin", "main"]);
        }

        /// A commit on `feat`, pushed.
        fn commit_feat(&self, path: &str, content: &str) {
            commit(&self.work, path, content, "more feature");
            git(&self.work, &["push", "-q", "origin", "feat"]);
        }

        fn head(&self) -> String {
            git(&self.work, &["rev-parse", "HEAD"])
        }

        fn origin_feat(&self) -> String {
            git(&self.origin, &["rev-parse", "refs/heads/feat"])
        }

        fn check(&self) -> CheckOutcome {
            check_base(&self.work, "main", "feat")
        }

        fn has_base(&self) -> bool {
            Command::new("git")
                .args([
                    "merge-base",
                    "--is-ancestor",
                    "refs/heads/main",
                    "refs/heads/feat",
                ])
                .current_dir(&self.origin)
                .status()
                .unwrap()
                .success()
        }
    }

    fn failure(outcome: CheckOutcome) -> String {
        match outcome {
            CheckOutcome::Failed(reason) => reason,
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    /// The files and reason of a conflict.
    fn conflict(outcome: CheckOutcome) -> (Vec<String>, String) {
        match outcome {
            CheckOutcome::Conflicted { files, reason } => (files, reason),
            other => panic!("expected a conflict, got {other:?}"),
        }
    }

    #[test]
    fn a_failure_names_the_files_of_the_base_conflict() {
        let mark = runkon_queue::BaseConflict {
            files: vec!["a.rs".to_string(), "b.rs".to_string()],
            since: crate::test_helpers::t0(),
        };
        assert_eq!(
            with_base_conflict_note("a check failed", "main", Some(&mark)),
            "a check failed; before its turn, merging origin/main conflicted in a.rs, b.rs"
        );
        assert_eq!(
            with_base_conflict_note("a check failed", "main", None),
            "a check failed"
        );
    }

    #[test]
    fn a_branch_that_has_the_base_is_left_alone() {
        let r = Repos::new();
        let before = r.origin_feat();
        assert!(matches!(r.check(), CheckOutcome::Passed { .. }));
        assert_eq!(r.origin_feat(), before);
        assert_eq!(r.head(), before);
    }

    #[test]
    fn a_clean_merge_without_verify_toml_is_pushed_with_no_build() {
        let r = Repos::new();
        r.advance_base("b.txt", "b\n");
        let outcome = r.check();
        let CheckOutcome::Passed { note: Some(note) } = outcome else {
            panic!("{outcome:?}");
        };
        assert!(note.contains("no build"), "{note}");
        assert!(r.has_base());
        assert_eq!(r.origin_feat(), r.head());
    }

    #[test]
    fn a_conflict_is_reported_with_the_files_and_leaves_the_branch() {
        let r = Repos::new();
        r.commit_feat("a.txt", "feature's a\n");
        r.advance_base("a.txt", "base's a\n");
        let before = r.head();
        let (files, reason) = conflict(r.check());
        assert_eq!(files, vec!["a.txt".to_string()]);
        assert!(reason.contains("conflicts in a.txt"), "{reason}");
        assert_eq!(r.head(), before);
        assert_eq!(r.origin_feat(), before);
        assert_eq!(git(&r.work, &["status", "--porcelain"]), "");
    }

    /// Two PRs that each add a row to the same table, as #4206 and the PR merged before it did.
    #[test]
    fn two_rows_added_to_the_same_readme_table_conflict_naming_the_file() {
        const README: &str = ".conductor/tests/README.md";
        let table = "| Case | Covers |\n|---|---|\n| base | the base |\n";
        let r = Repos::new();
        r.advance_base(README, table);
        git(&r.work, &["fetch", "-q", "origin"]);
        git(&r.work, &["merge", "-q", "--no-edit", "origin/main"]);
        git(&r.work, &["push", "-q", "origin", "feat"]);
        r.commit_feat(README, &format!("{table}| feat | the PR's case |\n"));
        r.advance_base(README, &format!("{table}| other | another PR's case |\n"));
        let before = r.head();
        let (files, reason) = conflict(r.check());
        assert_eq!(files, vec![README.to_string()]);
        assert!(reason.contains("conflicts in"), "{reason}");
        assert!(reason.contains(README), "{reason}");
        assert_eq!(r.head(), before);
        assert_eq!(r.origin_feat(), before);
        assert_eq!(git(&r.work, &["status", "--porcelain"]), "");
    }

    #[test]
    fn remote_head_reads_the_base_on_origin() {
        let r = Repos::new();
        let main = git(&r.origin, &["rev-parse", "refs/heads/main"]);
        assert_eq!(remote_head(&r.work, "main").unwrap(), Some(main.clone()));
        r.advance_base("b.txt", "b\n");
        let moved = remote_head(&r.work, "main").unwrap();
        assert!(moved.is_some());
        assert_ne!(moved, Some(main));
        assert_eq!(
            moved,
            Some(git(&r.origin, &["rev-parse", "refs/heads/main"]))
        );
        assert_eq!(remote_head(&r.work, "no-such-branch").unwrap(), None);
    }

    #[test]
    fn a_command_that_outlives_its_timeout_is_killed() {
        let mut cmd = std::process::Command::new("sleep");
        cmd.arg("30");
        let started = std::time::Instant::now();
        let err = run_with_timeout(cmd, Duration::from_millis(200)).unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_command_within_its_timeout_returns_its_stdout() {
        let mut cmd = std::process::Command::new("echo");
        cmd.arg("hi");
        assert_eq!(
            run_with_timeout(cmd, Duration::from_secs(10)).unwrap(),
            b"hi\n"
        );
    }

    #[test]
    fn a_failing_command_reports_its_exit_status_even_with_no_stderr() {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "exit 3"]);
        let err = run_with_timeout(cmd, Duration::from_secs(10)).unwrap_err();
        assert!(err.contains("exit"), "{err}");
        assert!(err.contains('3'), "{err}");
    }

    #[test]
    fn a_failing_command_reports_its_stderr_after_the_status() {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "echo boom >&2; exit 1"]);
        let err = run_with_timeout(cmd, Duration::from_secs(10)).unwrap_err();
        assert!(err.ends_with(": boom"), "{err}");
    }

    #[test]
    fn a_failing_build_fails_with_its_errors_and_resets_the_merge() {
        let r = Repos::new();
        r.commit_feat(
            VERIFY_CONFIG_PATH,
            "[commands]\nbuild = \"echo 'error[E0425]: cannot find function `gone`' && exit 1\"\n",
        );
        r.advance_base("b.txt", "b\n");
        let before = r.head();
        let reason = failure(r.check());
        assert!(reason.contains("the build (`echo"), "{reason}");
        assert!(
            reason.contains("error[E0425]: cannot find function `gone`"),
            "{reason}"
        );
        assert_eq!(r.head(), before);
        assert_eq!(r.origin_feat(), before);
        assert!(!r.has_base());
    }

    #[test]
    fn a_passing_build_runs_on_the_merge_and_is_pushed() {
        let r = Repos::new();
        // The build only passes with the base's file in the tree.
        r.commit_feat(
            VERIFY_CONFIG_PATH,
            "[commands]\nbuild = \"test -f b.txt\"\n",
        );
        r.advance_base("b.txt", "b\n");
        let outcome = r.check();
        assert!(
            matches!(outcome, CheckOutcome::Passed { .. }),
            "{outcome:?}"
        );
        assert!(r.has_base());
        assert_eq!(r.origin_feat(), r.head());
    }

    #[test]
    fn command_mode_with_no_build_is_pushed() {
        let r = Repos::new();
        r.commit_feat(VERIFY_CONFIG_PATH, "[commands]\n");
        r.advance_base("b.txt", "b\n");
        let outcome = r.check();
        assert!(
            matches!(outcome, CheckOutcome::Passed { .. }),
            "{outcome:?}"
        );
        assert!(r.has_base());
    }

    #[test]
    fn an_unpushed_local_commit_is_skipped() {
        let r = Repos::new();
        commit(&r.work, "local.txt", "x\n", "not pushed");
        r.advance_base("b.txt", "b\n");
        let before = r.head();
        assert!(matches!(r.check(), CheckOutcome::Skipped(_)));
        assert_eq!(r.head(), before);
    }

    #[test]
    fn a_dirty_worktree_is_skipped() {
        let r = Repos::new();
        std::fs::write(r.work.join("f.txt"), "edited\n").unwrap();
        r.advance_base("b.txt", "b\n");
        let outcome = r.check();
        assert!(matches!(outcome, CheckOutcome::Skipped(_)), "{outcome:?}");
        assert!(!r.has_base());
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_push_resets_the_merge() {
        use std::os::unix::fs::PermissionsExt;

        let r = Repos::new();
        r.advance_base("b.txt", "b\n");
        let hooks = r.origin.join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let hook = hooks.join("pre-receive");
        std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A global `core.hooksPath` would skip the hook.
        git(
            &r.origin,
            &["config", "core.hooksPath", hooks.to_str().unwrap()],
        );
        let before = r.head();
        let outcome = r.check();
        let CheckOutcome::Errored(reason) = outcome else {
            panic!("{outcome:?}");
        };
        assert!(reason.contains("couldn't push"), "{reason}");
        assert_eq!(r.head(), before);
        assert_eq!(r.origin_feat(), before);
    }

    #[test]
    fn a_merge_that_cannot_be_reset_fails() {
        let r = Repos::new();
        // The build leaves an index lock behind, so `git reset --hard` fails.
        r.commit_feat(
            VERIFY_CONFIG_PATH,
            "[commands]\nbuild = 'touch \"$(git rev-parse --git-dir)/index.lock\"; exit 1'\n",
        );
        r.advance_base("b.txt", "b\n");
        let before = r.origin_feat();
        let reason = failure(r.check());
        assert!(reason.contains("the build (`touch"), "{reason}");
        assert!(
            reason.contains("the unpushed merge is still in"),
            "{reason}"
        );
        assert_eq!(r.origin_feat(), before);
        assert_ne!(r.head(), before);
    }

    #[test]
    fn cargo_mode_fails_test_code_that_calls_what_the_base_removed() {
        let r = Repos::new();
        r.advance_base(
            "Cargo.toml",
            "[package]\nname = \"queue-base-check-fixture\"\nversion = \"0.0.0\"\n\
             edition = \"2021\"\n\n[workspace]\n",
        );
        r.advance_base("src/lib.rs", "pub fn gone() {}\n");
        git(&r.work, &["fetch", "-q", "origin"]);
        git(&r.work, &["merge", "-q", "--no-edit", "origin/main"]);
        r.commit_feat(VERIFY_CONFIG_PATH, "[features]\n");
        r.commit_feat(
            "tests/t.rs",
            "#[test]\nfn t() {\n    queue_base_check_fixture::gone();\n}\n",
        );
        r.advance_base("src/lib.rs", "\n");
        let before = r.head();
        let reason = failure(r.check());
        assert!(
            reason.contains("cargo test --workspace --no-run"),
            "{reason}"
        );
        assert!(reason.contains("gone"), "{reason}");
        assert_eq!(r.head(), before);
        assert_eq!(r.origin_feat(), before);
    }

    #[test]
    fn the_prebuild_runs_only_when_needed_and_possible() {
        let ran = |creates_exists: bool, requires_tool: &str, command: &str| {
            let tmp = tempfile::tempdir().unwrap();
            if creates_exists {
                std::fs::create_dir(tmp.path().join("dist")).unwrap();
            }
            let pre = PrebuildSettings {
                command: command.to_string(),
                creates: "dist".to_string(),
                requires_tool: requires_tool.to_string(),
                crates: Vec::new(),
            };
            let log = File::create(tmp.path().join("log")).unwrap();
            run_prebuild(tmp.path(), &pre, &log).unwrap();
            tmp.path().join("ran").exists()
        };
        assert!(ran(false, "", "touch ran"));
        assert!(ran(false, "bash", "touch ran"));
        assert!(!ran(true, "", "touch ran"));
        assert!(!ran(false, "no-such-tool-3934", "touch ran"));
        // A failing command isn't an error.
        assert!(ran(false, "", "touch ran; exit 1"));
    }

    #[test]
    fn crates_that_need_a_missing_prebuild_are_left_out() {
        let tmp = tempfile::tempdir().unwrap();
        let pre = PrebuildSettings {
            creates: "dist".to_string(),
            crates: vec!["web".to_string()],
            ..Default::default()
        };
        assert_eq!(excluded_crates(tmp.path(), &pre), vec!["web".to_string()]);
        std::fs::create_dir(tmp.path().join("dist")).unwrap();
        assert!(excluded_crates(tmp.path(), &pre).is_empty());
    }

    fn plan_of(text: &str) -> BuildPlan {
        build_plan(Some(
            &parse_verify_config(text, VERIFY_CONFIG_PATH).unwrap(),
        ))
    }

    #[test]
    fn the_build_follows_verify_toml() {
        assert_eq!(build_plan(None), BuildPlan::None);
        assert_eq!(
            build_plan(Some(&VerifyConfig::default())),
            BuildPlan::None,
            "a missing file loads as the defaults"
        );
        assert_eq!(
            plan_of("[commands]\nbuild = \"make\"\n"),
            BuildPlan::Command("make".into())
        );
        assert_eq!(plan_of("[commands]\n"), BuildPlan::None);
        assert_eq!(
            plan_of("[features]\nconductor-core = [\"test-helpers\"]\n"),
            BuildPlan::Cargo {
                prebuild: None,
                features: vec!["conductor-core/test-helpers".into()],
            }
        );
        let BuildPlan::Cargo { prebuild, .. } = plan_of(
            "[prebuild]\ncommand = \"npm run build\"\ncreates = \"web/dist\"\n\
             requires_tool = \"npm\"\ncrates = [\"conductor-server\"]\n",
        ) else {
            panic!("cargo mode");
        };
        let prebuild = prebuild.unwrap();
        assert_eq!(prebuild.command, "npm run build");
        assert_eq!(prebuild.crates, vec!["conductor-server".to_string()]);
    }

    #[test]
    fn cargo_mode_builds_the_tests_of_the_workspace() {
        assert_eq!(
            cargo_args(&["a/x".into(), "b/y".into()], &["web".into()]).join(" "),
            "test --workspace --no-run --exclude web --features a/x,b/y"
        );
        assert_eq!(cargo_args(&[], &[]).join(" "), "test --workspace --no-run");
    }

    #[test]
    fn first_errors_keeps_the_error_lines_and_what_follows() {
        let mut log = String::from("   Compiling a\n");
        log.push_str("error[E0425]: cannot find function `gone`\n");
        for i in 0..12 {
            log.push_str(&format!("ctx {i}\n"));
        }
        log.push_str("error: aborting\nmore\n");
        let out = first_errors(&log);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], "error[E0425]: cannot find function `gone`");
        assert_eq!(lines[10], "ctx 9");
        assert_eq!(lines[11], "--");
        assert_eq!(lines[12], "error: aborting");
        assert!(!out.contains("Compiling"));
        assert!(!out.contains("ctx 10"));
    }

    #[test]
    fn first_errors_caps_the_lines() {
        let log: String = (0..100).map(|i| format!("error: e{i}\n")).collect();
        assert_eq!(first_errors(&log).lines().count(), ERROR_LINES);
    }

    #[test]
    fn first_errors_without_an_error_line_is_the_tail() {
        let log: String = (0..50).map(|i| format!("line {i}\n")).collect();
        let out = first_errors(&log);
        assert_eq!(out.lines().count(), TAIL_LINES);
        assert!(out.starts_with("line 20"));
        assert!(!is_error_line("warning: error: no"));
        assert!(!is_error_line("error[E12x]: no"));
        assert!(is_error_line("error[E0599]: yes"));
    }
}
