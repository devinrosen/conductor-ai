//! The queue's build of conductor from a base branch (#4752).
//!
//! The pipeline's scripts come from the branch a run works on, and its `conductor` is the installed
//! release. A ticket whose scripts call a `conductor pipeline` subcommand that its base branch has
//! and the release lacks, or answers differently, would fail. So for a repo that builds its own
//! conductor, the queue keeps a build of each base branch, and the runs it starts and resumes get
//! its path as `CONDUCTOR_BRANCH_BUILD`, which `lib-pipeline-conductor.sh` and `verify.sh` ask
//! first.
//!
//! - **Which repos.** The base branch's `.conductor/verify.toml` has the key `conductor` in the
//!   form `cargo run [flags] --bin <bin> [--]` ([`BuildSpec`]). It is read from `origin/<base>`,
//!   never from a PR. Any other repo gets no build, and nothing changes for it.
//! - **When.** When a lane has no build that counts for the branch's head. A build counts for a
//!   later head when every file changed in between is under `.conductor/`, `docs/` or `.github/`,
//!   or is a `*.md` file ([`keeps_build`]).
//! - **Where.** In the worktree `chore-build-conductor-<base>`, holding a place in the `compute`
//!   pool, with `cargo build [flags] --bin <bin>` ([`ThreadBuild`]). The binary goes to
//!   `~/.conductor/branch-builds/<repo>/<commit>/conductor`, with the build's log beside it and a
//!   `branch` file naming the base. Only the newest build of each branch is kept, with the ones a
//!   running item started with, and none once the branch is gone ([`prune`]).
//! - **What it may run.** Only `conductor pipeline` subcommands, which open no database or open
//!   it read-only. The engine, the queue and the records of a run stay the installed conductor.
//!
//! The runner's side (the holds, the park of a failed build, the retry) is in
//! `queue::runkon::passes` and `queue::runkon::host`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

use rusqlite::Connection;

use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::repo::Repo;

/// The folder under the conductor home that holds the builds.
pub const DIR: &str = "branch-builds";

/// The binary's file name in a build's folder.
pub const BINARY: &str = "conductor";

/// The file in a build's folder that names its base branch.
pub const BRANCH_FILE: &str = "branch";

/// The build's log in its folder.
pub const LOG_FILE: &str = "build.log";

/// The variable a run's script steps find the build's path in.
pub const ENV: &str = "CONDUCTOR_BRANCH_BUILD";

/// How long a build may take.
pub const BUILD_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// Where the key is read from, at the base branch's head.
const VERIFY_TOML: &str = ".conductor/verify.toml";

/// What the key `conductor = "cargo run [flags] --bin <bin> [--]"` builds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildSpec {
    /// The arguments after `cargo build`: the key's `--bin`, `-p`, `--release` and `--profile`.
    pub args: Vec<String>,
    /// The binary.
    pub bin: String,
}

impl BuildSpec {
    /// The build of the `conductor` key's words, `None` when it isn't `cargo run … --bin <bin>`.
    pub fn from_conductor_key(words: &[String]) -> Option<Self> {
        let args = conductor_verify::pipeline::verify_run::cargo_run_bin_args(words)?;
        let bin = bin_of(&args)?;
        Some(Self { args, bin })
    }

    /// `cargo`'s arguments: the build, with its artifacts as JSON on stdout and its messages as
    /// text on stderr.
    pub fn cargo_args(&self) -> Vec<String> {
        let mut args = vec!["build".to_string()];
        args.extend(self.args.iter().cloned());
        args.push("--message-format=json-render-diagnostics".to_string());
        args
    }
}

fn bin_of(args: &[String]) -> Option<String> {
    let mut words = args.iter();
    while let Some(w) = words.next() {
        if w == "--bin" {
            return words.next().cloned();
        }
        if let Some(bin) = w.strip_prefix("--bin=") {
            return Some(bin.to_string());
        }
    }
    None
}

/// The build that the text of a `verify.toml` asks for. `None` without the key `conductor` (its
/// default is the installed `conductor`), with a value that isn't `cargo run … --bin <bin>`, or
/// when the file can't be read: such a repo gets no build.
pub fn spec_of_verify_toml(text: &str) -> Option<BuildSpec> {
    let config = crate::pipeline::parse_verify_config(text, VERIFY_TOML).ok()?;
    BuildSpec::from_conductor_key(&config.conductor)
}

/// The head of a base branch on origin, and the build its `verify.toml` asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseHead {
    pub sha: String,
    /// `None` when the branch's repo doesn't build its own conductor.
    pub spec: Option<BuildSpec>,
}

/// Whether a build still counts after a change of `paths`: each is under `.conductor/`, `docs/`
/// or `.github/`, or is a `*.md` file. Any other file means a new build: a list of what the binary
/// is built from could miss one, and cargo compiles only what changed.
pub fn keeps_build(paths: &[String]) -> bool {
    paths.iter().all(|p| {
        [".conductor/", "docs/", ".github/"]
            .iter()
            .any(|dir| p.starts_with(dir))
            || p.ends_with(".md")
    })
}

// --- texts ------------------------------------------------------------------------------------

/// The held start of an item while its base branch's build runs.
pub fn building_reason(base: &str) -> String {
    format!("building conductor from {base}")
}

/// The held start of the branch's other items after its build failed and `parked` was parked.
pub fn failed_reason(base: &str, parked: &str) -> String {
    format!("the build of {base} failed; waiting for {parked}'s retry")
}

/// The `parked_reason` of the item parked for the failed build of `base` at `sha`.
pub fn park_reason(base: &str, sha: &str, failure: &BuildFailure) -> String {
    let head = format!(
        "branch build of {base} at {} failed: {}",
        crate::queue::branch_suites::short_sha(sha),
        failure.first_error
    );
    match &failure.log {
        Some(log) => format!("{head} (log: {})", log.display()),
        None => head,
    }
}

/// The line of a build's log that says why it failed: the first that starts with `error`, else
/// the last that isn't empty.
pub fn first_error_line(log: &str) -> String {
    let lines = || log.lines().map(str::trim).filter(|l| !l.is_empty());
    lines()
        .find(|l| l.starts_with("error"))
        .or_else(|| lines().next_back())
        .unwrap_or("the build failed without any output")
        .to_string()
}

// --- the builds on disk -----------------------------------------------------------------------

/// `~/.conductor/branch-builds`.
pub fn builds_root() -> PathBuf {
    crate::config::conductor_dir().join(DIR)
}

/// The folder of the build of `repo_slug` at `sha` under `root`.
pub fn build_dir(root: &Path, repo_slug: &str, sha: &str) -> PathBuf {
    root.join(repo_slug).join(sha)
}

/// The builds of `base` under `root` for `repo_slug` that have a binary: their commit and the
/// binary, newest first.
fn builds_of(
    root: &Path,
    repo_slug: &str,
    base: &str,
) -> Vec<(String, PathBuf, std::time::SystemTime)> {
    let Ok(entries) = std::fs::read_dir(root.join(repo_slug)) else {
        return Vec::new();
    };
    let mut found: Vec<(String, PathBuf, std::time::SystemTime)> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let dir = e.path();
            let branch = std::fs::read_to_string(dir.join(BRANCH_FILE)).ok()?;
            if branch.trim() != base {
                return None;
            }
            let binary = dir.join(BINARY);
            let modified = std::fs::metadata(&binary).ok()?.modified().ok()?;
            let sha = e.file_name().to_string_lossy().into_owned();
            Some((sha, binary, modified))
        })
        .collect();
    found.sort_by_key(|b| std::cmp::Reverse(b.2));
    found
}

/// The newest build of `base` under `root`: its commit and its binary. `None` when there is none.
pub fn find_build(root: &Path, repo_slug: &str, base: &str) -> Option<(String, PathBuf)> {
    builds_of(root, repo_slug, base)
        .into_iter()
        .next()
        .map(|(sha, binary, _)| (sha, binary))
}

/// Remove the builds of `base` under `root` whose binary isn't in `keep`. With an empty `keep`
/// every build of the branch goes, as when the branch is gone. Warnings only.
pub fn prune(root: &Path, repo_slug: &str, base: &str, keep: &HashSet<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root.join(repo_slug)) else {
        return;
    };
    for dir in entries.filter_map(|e| e.ok()).map(|e| e.path()) {
        let ours = std::fs::read_to_string(dir.join(BRANCH_FILE))
            .is_ok_and(|branch| branch.trim() == base);
        if !ours || keep.contains(&dir.join(BINARY)) {
            continue;
        }
        if let Err(e) = std::fs::remove_dir_all(&dir) {
            tracing::warn!("queue: removing the old build {}: {e}", dir.display());
        }
    }
}

// --- git --------------------------------------------------------------------------------------

/// The head of `origin/<base>` in `repo`'s checkout, after a fetch, and the build its
/// `verify.toml` asks for. `None` when origin has no such branch.
pub fn read_head(repo: &Repo, base: &str) -> Result<Option<BaseHead>> {
    let dir = Path::new(&repo.local_path);
    if let Some(warning) = crate::worktree::fetch_base_branch(&repo.local_path, base) {
        tracing::warn!("queue: the build of {base}: {warning}");
    }
    let reference = format!("refs/remotes/origin/{base}^{{commit}}");
    let out = crate::git::git_in(dir)
        .args(["rev-parse", "--verify", "--quiet", &reference])
        .output()
        .map_err(ConductorError::Io)?;
    if !out.status.success() {
        return Ok(None);
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let text = crate::git::file_at_ref(dir, &sha, VERIFY_TOML)?;
    Ok(Some(BaseHead {
        spec: text.as_deref().and_then(spec_of_verify_toml),
        sha,
    }))
}

/// The files changed from commit `from` to commit `to` in `repo`'s checkout.
pub fn changed_files(repo: &Repo, from: &str, to: &str) -> Result<Vec<String>> {
    let out = crate::git::check_output(crate::git::git_in(&repo.local_path).args([
        "diff",
        "--name-only",
        from,
        to,
        "--",
    ]))?;
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .filter(|l| !l.is_empty())
        .collect())
}

// --- the build --------------------------------------------------------------------------------

/// Why a build failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildFailure {
    /// [`first_error_line`] of its log.
    pub first_error: String,
    /// The log file, or `None` when none was written.
    pub log: Option<PathBuf>,
}

/// How a build ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildOutcome {
    /// The binary.
    Built(PathBuf),
    Failed(BuildFailure),
}

/// A build that runs; the runner polls it.
pub trait PendingBuild: Send {
    /// How it ended, or `None` while it runs.
    fn poll(&mut self) -> Option<BuildOutcome>;
}

/// The build of `spec` for `repo`'s `base` at `sha` that [`ThreadBuild::spawn`] starts.
#[derive(Debug, Clone)]
pub struct BuildRequest<'a> {
    pub repo: &'a Repo,
    pub base: &'a str,
    pub sha: &'a str,
    pub spec: &'a BuildSpec,
}

/// A build on a thread of its own, with its own connection.
pub struct ThreadBuild {
    rx: mpsc::Receiver<BuildOutcome>,
}

impl ThreadBuild {
    /// Start the build of `request` with the database at `db` (the caller's, never the default:
    /// a test's runner must not open the real one), into `root`.
    pub fn spawn(
        db: PathBuf,
        config: &Config,
        request: &BuildRequest<'_>,
        root: PathBuf,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::channel();
        let job = Job {
            db,
            config: config.clone(),
            repo: request.repo.clone(),
            base: request.base.to_string(),
            sha: request.sha.to_string(),
            spec: request.spec.clone(),
            root,
        };
        std::thread::Builder::new()
            .name("queue-branch-build".to_string())
            .spawn(move || {
                let _ = tx.send(job.run());
            })
            .map_err(ConductorError::Io)?;
        Ok(Self { rx })
    }
}

impl PendingBuild for ThreadBuild {
    fn poll(&mut self) -> Option<BuildOutcome> {
        match self.rx.try_recv() {
            Ok(outcome) => Some(outcome),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(BuildOutcome::Failed(BuildFailure {
                first_error: "the build thread ended without sending a result".to_string(),
                log: None,
            })),
        }
    }
}

/// The worktree a base branch is built in.
pub fn worktree_name(base: &str) -> String {
    format!(
        "chore-build-conductor-{}",
        crate::queue::branch_suites::worktree_safe(base)
    )
}

/// Write the branch file and the log of a failed build into `dir`. When a write fails, the log
/// isn't named and the error is added to `first_error`, so the parked reason says why.
fn record_failure(dir: &Path, base: &str, log: &Path, text: &str) -> BuildFailure {
    let written = std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(dir.join(BRANCH_FILE), format!("{base}\n")))
        .and_then(|()| std::fs::write(log, format!("{text}\n")));
    let first_error = first_error_line(text);
    match written {
        Ok(()) => BuildFailure {
            first_error,
            log: Some(log.to_path_buf()),
        },
        Err(e) => BuildFailure {
            first_error: format!("{first_error} (log not written: {e})"),
            log: None,
        },
    }
}

struct Job {
    db: PathBuf,
    config: Config,
    repo: Repo,
    base: String,
    sha: String,
    spec: BuildSpec,
    root: PathBuf,
}

impl Job {
    fn run(self) -> BuildOutcome {
        let dir = build_dir(&self.root, &self.repo.slug, &self.sha);
        let log = dir.join(LOG_FILE);
        let failed =
            |text: String| BuildOutcome::Failed(record_failure(&dir, &self.base, &log, &text));
        let place = match ComputePlace::take(&self.db, &self.config, &self.repo.slug, &self.base) {
            Ok(place) => place,
            Err(e) => return failed(format!("error: taking a place in the compute pool: {e}")),
        };
        let outcome = self
            .build(&dir, &log)
            .unwrap_or_else(|e| failed(format!("error: {e}")));
        place.leave();
        outcome
    }

    fn build(&self, dir: &Path, log: &Path) -> Result<BuildOutcome> {
        let conn = crate::db::open_database(&self.db)?;
        let (worktree, _) = crate::queue::branch_suites::prepare_worktree_named(
            &conn,
            &self.config,
            &self.repo,
            &worktree_name(&self.base),
            &self.base,
            Some(&self.sha),
        )?;
        drop(conn);
        std::fs::create_dir_all(dir)?;
        // Named from the start, so that pruning finds a failed build's folder too.
        std::fs::write(dir.join(BRANCH_FILE), format!("{}\n", self.base))?;
        let mut cmd = Command::new("cargo");
        cmd.args(self.spec.cargo_args()).current_dir(&worktree.path);
        // The worktree builds in its own target/, whatever the runner was started with.
        for name in ["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"] {
            cmd.env_remove(name);
        }
        let (status, stdout, stderr) =
            crate::queue::base_check::run_output_with_timeout(cmd, BUILD_TIMEOUT)
                .map_err(|e| ConductorError::InvalidInput(format!("cargo build: {e}")))?;
        let text = String::from_utf8_lossy(&stderr).into_owned();
        std::fs::write(log, &text)?;
        if !status.success() {
            return Ok(BuildOutcome::Failed(BuildFailure {
                first_error: first_error_line(&text),
                log: Some(log.to_path_buf()),
            }));
        }
        let Some(built) = executable_of(&String::from_utf8_lossy(&stdout), &self.spec.bin) else {
            let why = format!("error: cargo build named no binary {}", self.spec.bin);
            std::fs::write(log, format!("{text}\n{why}\n"))?;
            return Ok(BuildOutcome::Failed(BuildFailure {
                first_error: why,
                log: Some(log.to_path_buf()),
            }));
        };
        let binary = dir.join(BINARY);
        std::fs::copy(&built, &binary)?;
        Ok(BuildOutcome::Built(binary))
    }
}

/// The binary `bin` that cargo's JSON messages `stdout` name.
pub fn executable_of(stdout: &str, bin: &str) -> Option<PathBuf> {
    stdout.lines().rev().find_map(|line| {
        let v: serde_json::Value = serde_json::from_str(line).ok()?;
        let target = v.get("target")?;
        let is_bin = target
            .get("kind")?
            .as_array()?
            .iter()
            .any(|k| k.as_str() == Some("bin"));
        let named = target.get("name")?.as_str() == Some(bin);
        (v.get("reason")?.as_str() == Some("compiler-artifact") && is_bin && named)
            .then(|| v.get("executable")?.as_str().map(PathBuf::from))
            .flatten()
    })
}

/// A build's place in the `compute` pool, held by a thread that renews it until the build ends.
struct ComputePlace {
    stop: mpsc::Sender<()>,
    done: std::thread::JoinHandle<()>,
}

impl ComputePlace {
    /// Wait for a place, then keep it on a thread of its own.
    fn take(db: &Path, config: &Config, repo_slug: &str, base: &str) -> Result<Self> {
        use crate::queue::pool_run::{Caller, PoolLine, Turn, POLL_EVERY, RENEW_EVERY};
        let (has_tx, has_rx) = mpsc::channel::<std::result::Result<(), String>>();
        let (stop, stop_rx) = mpsc::channel::<()>();
        let db = db.to_path_buf();
        let config = config.clone();
        let label = format!("build conductor {repo_slug} {base}");
        let base = base.to_string();
        let done = std::thread::Builder::new()
            .name("queue-branch-build-place".to_string())
            .spawn(move || {
                let hold = || -> Result<()> {
                    let conn: Connection = crate::db::open_database(&db)?;
                    let caller = Caller {
                        label: Some(label.clone()),
                        pid: std::process::id(),
                        ..Caller::default()
                    };
                    let pool = runkon_pool::PoolKey::new(crate::queue::runkon::item::COMPUTE_POOL);
                    let command = vec!["cargo".to_string(), "build".to_string()];
                    let mut line = PoolLine::new(&conn, &config, pool, &caller, &command)?;
                    loop {
                        match line.try_start(chrono::Utc::now())? {
                            Turn::HasPlace | Turn::RunsUnder => break,
                            Turn::Waits => {
                                if stop_rx.recv_timeout(to_std(POLL_EVERY)).is_ok() {
                                    return line.leave();
                                }
                            }
                        }
                    }
                    let _ = has_tx.send(Ok(()));
                    while let Err(mpsc::RecvTimeoutError::Timeout) =
                        stop_rx.recv_timeout(to_std(RENEW_EVERY))
                    {
                        if let Err(e) = line.keep(chrono::Utc::now()) {
                            tracing::warn!("queue: renewing the place of the build of {base}: {e}");
                        }
                    }
                    line.leave()
                };
                if let Err(e) = hold() {
                    let _ = has_tx.send(Err(e.to_string()));
                }
            })
            .map_err(ConductorError::Io)?;
        match has_rx.recv() {
            Ok(Ok(())) => Ok(Self { stop, done }),
            Ok(Err(e)) => Err(ConductorError::InvalidInput(e)),
            Err(_) => Err(ConductorError::InvalidInput(
                "the compute pool's line ended without a place".to_string(),
            )),
        }
    }

    fn leave(self) {
        let _ = self.stop.send(());
        let _ = self.done.join();
    }
}

fn to_std(d: chrono::Duration) -> Duration {
    d.to_std().unwrap_or(Duration::from_secs(5))
}

#[cfg(test)]
mod tests;
