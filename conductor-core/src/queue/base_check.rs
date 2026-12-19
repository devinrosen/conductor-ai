//! Bringing the new base into the next PRs (#3934): conductor's side of the follow-up checks
//! ([`super::follow_up`]).
//!
//! When the queue sees a merge into a base (its own `verify-and-merge` completing, or an item's
//! PR merged outside the queue), every other `approved` item on that repo and base gets a base
//! check before its turn ([`on_merged`]). The check ([`check_base`]) merges the new
//! `origin/<base>` into the item's PR branch, runs the build `verify.toml` chooses
//! ([`build_plan`]) and pushes a clean result. A conflict or a failed build resets the merge and
//! parks the item from the merge lane with the conflicting files or the compiler errors, so its
//! `verify-and-merge` never starts.
//!
//! The checks make no agent calls and take no usage admission or `max_concurrent` slot. They run
//! one at a time on a thread ([`ThreadCheck`]), only while no merge uses the lane, and the base's
//! next merge waits for them ([`super::runner`]'s `start_merge`).
//!
//! The check's hold on the lane is the runner's alone: [`Lanes`] reads the database and doesn't
//! see it. So a merge whose gate a person answers while a check runs continues alongside it.
//! They work in different worktrees, and when that merge completes, the items on its base are
//! checked again, the one in flight included, so none is left judged against the old base.
//!
//! A check that couldn't be carried out (a fetch, the build's launch or the push failed) parks
//! nothing and is reported as the runner's error.
//!
//! The checks live in the runner's memory: a restart drops the pending ones, and `verify-and-merge` still brings the base in at
//! the item's turn.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;

use rusqlite::Connection;

use super::after::{fetch_base, merge_base, push_head, MergeOutcome};
use super::follow_up::{CheckOutcome, FollowUpEvent, FollowUpHost, FollowUps, PendingCheck};
use super::lane::Lanes;
use super::runner::{merge_hold, note_error, park, ParkSpec, QueueHost, RunnerState, TickReport};
use super::{
    find_item, get_item, item_worktree, list_items, set_merge_run, ParkedFrom, QueueItem,
    QueueState,
};
use crate::config::Config;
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
    format!("{}\0{}", item.repo_id, item.base_branch)
}

/// `merged` just merged into its base: queue a base check for every other `approved` item on the
/// same repo and base, in queue order. A failure is noted in `report`.
pub(super) fn on_merged(
    conn: &Connection,
    state: &mut RunnerState,
    merged: &QueueItem,
    report: &mut TickReport,
) {
    if let Err(e) = queue_checks(conn, state, merged) {
        note_error(
            report,
            format!(
                "queueing the base checks after {} merged: {e}",
                merged.label()
            ),
        );
    }
}

fn queue_checks(conn: &Connection, state: &mut RunnerState, merged: &QueueItem) -> Result<()> {
    queue_checks_of(&mut state.follow_ups, list_items(conn)?, merged);
    Ok(())
}

/// Queue a base check in `follow_ups` for each of `items` that is `approved` on the base `merged`
/// just merged into.
pub(super) fn queue_checks_of(
    follow_ups: &mut FollowUps,
    items: Vec<QueueItem>,
    merged: &QueueItem,
) {
    let later: Vec<QueueItem> = items
        .into_iter()
        .filter(|i| {
            i.id != merged.id
                && i.state == QueueState::Approved
                && i.repo_id == merged.repo_id
                && i.base_branch == merged.base_branch
        })
        .collect();
    if later.is_empty() {
        return;
    }
    tracing::info!(
        "queue runner: {} merged into {}: bringing it into {} before their turn",
        merged.label(),
        merged.base_branch,
        later
            .iter()
            .map(QueueItem::label)
            .collect::<Vec<_>>()
            .join(", ")
    );
    follow_ups.on_finished(&lane_key(merged), later.into_iter().map(|i| i.id));
}

/// The tick's step: act on the check in flight, then start the next one when the lane is free.
pub(super) fn run_base_checks(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    state: &mut RunnerState,
    report: &mut TickReport,
) {
    if state.follow_ups.is_idle() {
        return;
    }
    let mut db = DbHost {
        conn,
        config,
        host,
        errors: Vec::new(),
    };
    let events = state.follow_ups.step(&mut db);
    record(conn, report, events, db.errors);
}

/// Act on the check in flight once it is done, starting no other: a runner that stops waits
/// through this so it leaves no half-done merge in a worktree.
pub(super) fn finish_in_flight(
    conn: &Connection,
    config: &Config,
    host: &dyn QueueHost,
    state: &mut RunnerState,
    report: &mut TickReport,
) {
    let mut db = DbHost {
        conn,
        config,
        host,
        errors: Vec::new(),
    };
    let events = state.follow_ups.poll_in_flight(&mut db);
    record(conn, report, events, db.errors);
}

fn record(
    conn: &Connection,
    report: &mut TickReport,
    events: Vec<FollowUpEvent>,
    errors: Vec<String>,
) {
    let label = |id: &str| {
        find_item(conn, id)
            .ok()
            .flatten()
            .map_or_else(|| id.to_string(), |i| i.label())
    };
    for event in events {
        match event {
            FollowUpEvent::Started { item } => {
                tracing::info!("queue runner: {}: base check started", label(&item));
                report.base_checks.push(item);
            }
            FollowUpEvent::Passed { item, note } => tracing::info!(
                "queue runner: {}: base check passed{}",
                label(&item),
                note.map(|n| format!(" ({n})")).unwrap_or_default()
            ),
            FollowUpEvent::Skipped { item, reason } => {
                tracing::info!(
                    "queue runner: {}: base check skipped: {reason}",
                    label(&item)
                )
            }
            FollowUpEvent::Errored { item, reason } => note_error(
                report,
                format!("the base check of {}: {reason}", label(&item)),
            ),
            FollowUpEvent::Dropped { item } => tracing::info!(
                "queue runner: {}: no base check: it is no longer approved, is held or has a \
                 live run",
                label(&item)
            ),
            FollowUpEvent::Failed {
                item,
                reason,
                park_error: None,
            } => {
                tracing::info!(
                    "queue runner: {}: base check failed: {reason}",
                    label(&item)
                );
                report.moved.push(item);
            }
            FollowUpEvent::Failed {
                item,
                reason,
                park_error: Some(e),
            } => note_error(
                report,
                format!(
                    "parking {} after its base check failed ({reason}): {e}",
                    label(&item)
                ),
            ),
        }
    }
    for e in errors {
        note_error(report, e);
    }
}

/// The reason an item parks with whose check failed with `reason`.
pub(super) fn park_reason(base: &str, reason: &str) -> String {
    format!("after a merge into {base}: {reason}")
}

/// The follow-up host over the queue's database.
struct DbHost<'a> {
    conn: &'a Connection,
    config: &'a Config,
    host: &'a dyn QueueHost,
    errors: Vec<String>,
}

impl DbHost<'_> {
    /// Still `approved`, with a worktree, no live `verify-and-merge` run and no
    /// `[[queue.hold_merge]]` rule that holds it for a person to merge.
    fn needs_check(&self, item_id: &str) -> Result<bool> {
        use crate::workflow::{classify_run, RunClass};

        let Some(item) = find_item(self.conn, item_id)? else {
            return Ok(false);
        };
        if item.state != QueueState::Approved || item.worktree_id.is_none() {
            return Ok(false);
        }
        if let Some(run_id) = item.merge_run_id.as_deref() {
            if matches!(classify_run(self.conn, run_id)?, RunClass::Live { .. }) {
                return Ok(false);
            }
        }
        // Rules that can't be read are `start_merge`'s to report: it parks the item.
        Ok(matches!(
            merge_hold(self.conn, self.config, &item),
            Ok(None)
        ))
    }

    fn park_item(&self, item_id: &str, reason: &str) -> Result<()> {
        let item = get_item(self.conn, item_id)?;
        // Something else moved it while the check ran: its new state decides.
        if item.state != QueueState::Approved {
            tracing::info!(
                "queue runner: {}: not parked after its base check failed: it is {} now",
                item.label(),
                item.state
            );
            return Ok(());
        }
        // After `queue approve` the item still has the refused run's id; this park has none.
        if item.merge_run_id.is_some() {
            set_merge_run(self.conn, item_id, None)?;
        }
        let item = get_item(self.conn, item_id)?;
        let reason = park_reason(&item.base_branch, reason);
        park(
            self.conn,
            self.config,
            self.host,
            &item,
            &ParkSpec {
                reason: &reason,
                from: ParkedFrom::Merge,
                sign_off_needed: false,
                run_id: None,
                failed_step: None,
                already_fixed: None,
            },
        )
    }
}

impl FollowUpHost for DbHost<'_> {
    fn eligible(&mut self, _lane: &str, item: &str) -> bool {
        self.needs_check(item).unwrap_or_else(|e| {
            self.errors
                .push(format!("deciding whether {item} needs a base check: {e}"));
            false
        })
    }

    /// The merge lane is machine-wide: free when no merge uses it or waits to continue in it.
    fn lane_free(&mut self, _lane: &str) -> bool {
        let read = list_items(self.conn).and_then(|items| Lanes::read(self.conn, &items, false));
        match read {
            // No `merging` item has the empty id, so this asks about every merge.
            Ok(lanes) => lanes.blocker("").is_none(),
            Err(e) => {
                self.errors
                    .push(format!("reading the merge lane for a base check: {e}"));
                false
            }
        }
    }

    fn start(
        &mut self,
        _lane: &str,
        item_id: &str,
    ) -> std::result::Result<Box<dyn PendingCheck>, String> {
        let item = get_item(self.conn, item_id).map_err(|e| e.to_string())?;
        let worktree = item_worktree(self.conn, self.config, &item)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("no worktree recorded for {}", item.label()))?;
        self.host
            .start_base_check(self.conn, self.config, &item, &worktree)
            .map_err(|e| format!("starting the base check of {}: {e}", item.label()))
    }

    fn park(&mut self, item: &str, reason: &str) -> std::result::Result<(), String> {
        self.park_item(item, reason).map_err(|e| e.to_string())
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
/// - Failed on a conflict (aborted, with the files) or a failed build (the merge is reset, with
///   the first compiler errors). Nothing is pushed.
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
    match merge_base(dir, base) {
        Ok(MergeOutcome::UpToDate) => {
            return CheckOutcome::Passed {
                note: Some(format!("already has {remote}")),
            }
        }
        Ok(MergeOutcome::Merged) => {}
        // The conflict, with its files; the merge was aborted.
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
    fn a_conflict_fails_with_the_files_and_leaves_the_branch() {
        let r = Repos::new();
        r.commit_feat("a.txt", "feature's a\n");
        r.advance_base("a.txt", "base's a\n");
        let before = r.head();
        let reason = failure(r.check());
        assert!(reason.contains("conflicts in a.txt"), "{reason}");
        assert_eq!(r.head(), before);
        assert_eq!(r.origin_feat(), before);
        assert_eq!(git(&r.work, &["status", "--porcelain"]), "");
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
             requires_tool = \"npm\"\ncrates = [\"conductor-web\"]\n",
        ) else {
            panic!("cargo mode");
        };
        let prebuild = prebuild.unwrap();
        assert_eq!(prebuild.command, "npm run build");
        assert_eq!(prebuild.crates, vec!["conductor-web".to_string()]);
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
