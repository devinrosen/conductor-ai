//! What `conductor queue` and the MCP queue tools share: the commands' messages, the usage check of
//! a start, and starting the runner process itself (#3495).
//!
//! The runner is `conductor queue run --foreground`
//! ([`run_loop`](conductor_core::queue::runkon::run_loop)), started by its launchd agent when that
//! is installed (#4597) and detached otherwise, and starts its runs with the
//! [`CliQueueLauncher`](crate::queue_launcher::CliQueueLauncher).

use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::Context;
use chrono::{DateTime, Utc};
use rusqlite::Connection;

use conductor_core::config::Config;
use conductor_core::error::Result as CoreResult;
use conductor_core::queue::assignments::{
    self, AssignRequest, Assigned, Assignment, RunsChoice, Source, Unassigned,
};
use conductor_core::queue::display::external_wait_text;
use conductor_core::queue::pools::{
    self, describe_holder, HolderView, LiveCapacity, LivePoolSize, PoolCapacity, PoolOverview,
    PoolView, WaiterRank,
};
use conductor_core::queue::priority::WaiterKey;
use conductor_core::queue::runner::{self, RunnerStatus, StopWithdrawn};
use conductor_core::queue::step_pools::UnpooledStep;
use conductor_core::queue::{self, QueueItem};
use conductor_core::repo::Repo;
use conductor_core::server_service::log::runner_path;
use conductor_core::server_service::queue_runner::{system_runner_agent, QueueRunnerService};
use conductor_core::usage::admission::{admit_workflow, AdmissionDecision};
use conductor_core::usage::{
    render_usage_text, usage_report_with_estimate, ProbeMode, UsageProber,
};

/// The usage admission check for starting `workflow` in `repo`. The worktree may not exist yet:
/// the repo checkout locates the definition and any workflows it calls.
pub(crate) fn admit_start(
    conn: &Connection,
    config: &Config,
    workflow: &str,
    repo: &Repo,
) -> CoreResult<AdmissionDecision> {
    let path = &repo.local_path;
    let def = conductor_core::workflow::load_def_by_name(path, path, workflow)?;
    admit_workflow(conn, config, &def, Some(&repo.id), path, path, false)
}

/// `queue retry`: re-queue a failed item, or with `after` make it wait for that queued ticket
/// to merge first (the checks live in [`queue::retry_item_after`]). The one path the CLI and
/// `conductor_queue_retry` share. Returns the message to print.
pub fn retry(
    conn: &Connection,
    spec: &str,
    request: &queue::RetryRequest,
    after: Option<&str>,
    max_turns: Option<u32>,
    actor: impl Into<queue::Caller>,
) -> anyhow::Result<String> {
    // Read first: once the retry is recorded, nothing may report it as failed.
    let runner = runner::runner_status(conn)?;
    let closer = &queue::GhIssueCloser;
    let options = queue::RetryOptions { after, max_turns };
    let outcome =
        queue::retry_item_after_at(conn, spec, request, closer, options, Utc::now(), actor)?;
    Ok(outcome.message(runner.running))
}

/// `queue watch-mode`: show the watch mode in force, or set `mode` for `duration` (#3999). Only
/// a person may set it; an agent's call is refused. Returns what to print: the mode, until when,
/// what it allows and the modes there are, or with `json` the mode as JSON.
pub fn watch_mode(
    conn: &Connection,
    config: &Config,
    mode: Option<&str>,
    duration: Option<&str>,
    json: bool,
    caller: &queue::Caller,
) -> anyhow::Result<String> {
    use queue::watch;
    let modes = config.watch_modes();
    let now = Utc::now();
    let status = match mode {
        Some(mode) => {
            let duration = duration.map(watch::parse_for).transpose()?;
            watch::set_watch_mode(conn, &modes, mode, duration, caller, now)?
        }
        None => config.current_watch_mode(conn, now)?,
    };
    if json {
        return Ok(serde_json::to_string_pretty(&status)?);
    }
    let verb = if mode.is_some() { "Set" } else { "Now" };
    let mut text = format!(
        "{verb}: watch mode {}\nAn agent may: {}.\nA repo's [queue.agent] can allow less, and a \
         repo without one allows agents nothing.\nThe modes: {}.",
        status.line(),
        status.limits.summary(),
        modes.names().join(", ")
    );
    text.push_str(&old_fix_names_note(modes.old_names()));
    Ok(text)
}

/// The line that names the old names of `fixes` config.toml uses (#4629), or nothing.
fn old_fix_names_note(old: &[String]) -> String {
    if old.is_empty() {
        return String::new();
    }
    format!(
        "\nconfig.toml uses an old name, read as `fixes`: {}. Write `fixes = {{ attempts = N, \
         longest = \"1h\" }}` or `fixes = \"none\"` instead.",
        old.join(", ")
    )
}

/// `queue recheck`: check a ticket that hasn't started again (the checks live in
/// [`queue::recheck_item`]). The one path the CLI and `conductor_queue_recheck` share. Returns the
/// message to print.
pub fn recheck(
    conn: &Connection,
    config: &Config,
    spec: &str,
    actor: impl Into<queue::Caller>,
) -> anyhow::Result<String> {
    // Read first: once the recheck is recorded, nothing may report it as failed.
    let runner = runner::runner_status(conn)?;
    let outcome = queue::recheck_item(conn, config, spec, actor)?;
    Ok(outcome.message(runner.running))
}

/// `queue answer`: post the answer to a held ticket's questions, sync the ticket and check it
/// again (the steps and refusals live in [`queue::answer_item`]). The one path the CLI and
/// `conductor_queue_answer` share. Returns the message to print.
pub fn answer(
    conn: &Connection,
    config: &Config,
    spec: &str,
    text: &str,
    caller: impl Into<queue::Caller>,
    github: &dyn queue::AnswerGithub,
    visibility: &dyn conductor_core::private_names::VisibilitySource,
) -> anyhow::Result<String> {
    // Read first: once the comment is posted, only the answer's own errors may report a failure.
    let runner = runner::runner_status(conn)?;
    let outcome = queue::answer_item(conn, config, spec, text, caller, github, visibility)?;
    Ok(outcome.message(runner.running))
}

/// `queue branch-suites <repo> --base <base>` (#4491) with `--run` or `--accept`: run the device
/// suites of the base again, or lift its hold without a pass. The one path the CLI and
/// `conductor_queue_branch_suites` share. Returns the message to print; `None` without an action,
/// which only shows the state.
pub fn branch_suites(
    conn: &Connection,
    config: &Config,
    repo: &str,
    base: &str,
    run: bool,
    accept: bool,
    caller: &queue::Caller,
) -> anyhow::Result<Option<String>> {
    if run && accept {
        anyhow::bail!("give --run or --accept, not both");
    }
    let repo = queue::find_repo(conn, config, repo)?;
    let now = Utc::now();
    if run {
        let launcher = crate::queue_launcher::CliQueueLauncher;
        let run_id =
            queue::branch_suites::request_run(conn, config, &launcher, &repo, base, caller, now)?;
        return Ok(Some(format!(
            "The device suites of {} {base} run again on its newest commit: run {run_id}. A \
             pass lifts the hold.",
            repo.slug
        )));
    }
    if accept {
        queue::branch_suites::check_base_name(base)?;
        let head = queue::base_check::remote_head(Path::new(&repo.local_path), base)?
            .ok_or_else(|| anyhow::anyhow!("origin of {} has no branch {base}", repo.slug))?;
        queue::branch_suites::accept(conn, &repo, base, &head, caller, now)?;
        return Ok(Some(format!(
            "Accepted the device suites of {} {base} at {}: merges into it go on, and the \
             suites run again at the next run.",
            repo.slug,
            queue::branch_suites::short_sha(&head)
        )));
    }
    Ok(None)
}

/// `queue fixing`: mark a failed item as being fixed with `note` for `hours`, or with `clear`
/// remove the mark (the checks live in [`queue::mark_fixing`] and [`queue::clear_fixing`]). The
/// one path the CLI and `conductor_queue_fixing` share. Returns the message to print.
pub fn fixing(
    conn: &Connection,
    spec: &str,
    note: Option<&str>,
    hours: Option<u32>,
    clear: bool,
    actor: impl Into<queue::Caller>,
) -> anyhow::Result<String> {
    let caller = actor.into();
    if clear {
        let item = queue::clear_fixing(conn, spec, caller.actor)?;
        return Ok(format!(
            "Removed the being-fixed mark of {}: it is failed again and needs a person.",
            item.label()
        ));
    }
    let note = note.ok_or_else(|| anyhow::anyhow!("give a note, or clear the mark"))?;
    let item = queue::mark_fixing(conn, spec, note, hours, Utc::now(), caller)?;
    let label = item.label();
    let until = item
        .being_fixed
        .as_ref()
        .map(|b| b.until_local())
        .unwrap_or_default();
    Ok(format!(
        "Marked {label} as being fixed until {until}: {note}. It doesn't need a person until \
         then, the queue runner doesn't start it and the items behind it keep waiting. Retry it \
         once it is fixed (which ends the mark), or remove the mark with `conductor queue fixing \
         {label} --clear`.",
        note = note.trim()
    ))
}

/// `queue hold`: hold an item's merge until the queued ticket `after` names merges, or with
/// `clear` end the hold (the checks live in [`queue::hold_item`] and [`queue::clear_hold`]). The
/// one path the CLI and `conductor_queue_hold` share. Returns the message to print.
pub fn hold(
    conn: &Connection,
    spec: &str,
    after: Option<&str>,
    clear: bool,
) -> anyhow::Result<String> {
    if clear {
        let item = queue::clear_hold(conn, spec)?;
        return Ok(format!(
            "Ended the hold on {}'s merge: it merges at its turn once it is approved.",
            item.label()
        ));
    }
    let after = after.ok_or_else(|| anyhow::anyhow!("give --after <ticket>, or clear the hold"))?;
    let outcome = queue::hold_item(conn, spec, after)?;
    let label = outcome.item.label();
    let other = &outcome.after;
    let replaced = outcome
        .replaced
        .as_deref()
        .map(|old| format!(" It replaces the hold after {old}."))
        .unwrap_or_default();
    if outcome.after_done {
        return Ok(format!(
            "{other} is already done, so the hold on {label}'s merge is released at the queue \
             runner's next poll.{replaced}"
        ));
    }
    Ok(format!(
        "Held {label}'s merge until {other} merges. {label} stays {state} and its run goes on; \
         its merge starts once {other} has merged. If {other} fails, needs a person or leaves \
         the queue, {label} is parked as a failed merge once it is approved. End the hold with \
         `conductor queue hold {label} --clear`.{replaced}",
        state = outcome.item.state
    ))
}

/// `queue move`: move `tickets`, as one block in the order given, directly before or after the
/// queued ticket `before` or `after` names, `first` (ahead of every item not yet started) or
/// `last` (the checks live in [`queue::resolve_place`] and [`queue::move_items_to`]). The one
/// path the CLI and `conductor_queue_move` share. Returns the message to print.
pub fn move_tickets(
    conn: &Connection,
    tickets: &[String],
    before: Option<&str>,
    after: Option<&str>,
    first: bool,
    last: bool,
) -> anyhow::Result<String> {
    if tickets.is_empty() {
        anyhow::bail!("name at least one ticket to move");
    }
    let items = tickets
        .iter()
        .map(|t| queue::resolve_item(conn, t))
        .collect::<CoreResult<Vec<QueueItem>>>()?;
    let place = queue::resolve_place(conn, before, after, first, last)?
        .ok_or_else(|| anyhow::anyhow!(queue::NO_ANCHOR))?;
    let ids: Vec<String> = items.iter().map(|i| i.id.clone()).collect();
    queue::move_items_to(conn, &ids, &place)?;
    let mut labels: Vec<String> = Vec::new();
    for item in &items {
        let label = item.label();
        if !labels.contains(&label) {
            labels.push(label);
        }
    }
    let labels = labels.join(", ");
    Ok(match &place {
        queue::QueuePlace::Anchor(anchor) => format!(
            "Moved {labels} {} {}",
            anchor.placement.as_str(),
            anchor.label
        ),
        queue::QueuePlace::First => {
            format!("Moved {labels} first, ahead of every item not yet started")
        }
        queue::QueuePlace::Last => format!("Moved {labels} last"),
    })
}

/// `queue approve`: record a person's sign-off on an item whose PR's review was a COMMENT, or
/// start an item its check held as not ready anyway, or one held only by blockers that aren't
/// synced tickets (the checks live in [`queue::approve_item`]). The one path the CLI and
/// `conductor_queue_approve` share. Returns the message to print.
pub fn approve(
    conn: &Connection,
    config: &Config,
    spec: &str,
    actor: impl Into<queue::Caller>,
) -> anyhow::Result<String> {
    let lookup = queue::GhMergeLookup::new();
    let queue::Approval {
        item: approved,
        check_overridden,
        passed_over,
        author_approved,
    } = queue::approve_item(conn, config, spec, &lookup, actor)?;
    let runner = runner::runner_status(conn)?;
    // Held for its author (#4600): the approval is for the text that was read.
    if author_approved {
        let next = if runner.running {
            "The queue runner starts it at its next poll."
        } else {
            "The queue runner isn't running; start it with `conductor queue run`."
        };
        return Ok(format!(
            "Starting {}: you read it, so its author doesn't hold it. If its title or body \
             changes before it starts, it is held again. {next}",
            approved.label()
        ));
    }
    if check_overridden || !passed_over.is_empty() {
        let mut message = format!("Starting {} anyway", approved.label());
        if check_overridden {
            message.push_str(": its check found it not ready, and it won't be checked again");
        }
        message.push_str(". ");
        if !passed_over.is_empty() {
            message.push_str(&format!(
                "It doesn't wait for: {}. A blocker added later holds it again. ",
                passed_over.join(", ")
            ));
        }
        message.push_str(if !runner.running {
            "The queue runner isn't running; start it with `conductor queue run`."
        } else if passed_over.is_empty() {
            "The queue runner starts it once its blockers are done."
        } else {
            "The queue runner starts it when it is its turn."
        });
        return Ok(message);
    }
    let next = if runner.running {
        "The queue runner will verify and merge it at its next poll."
    } else {
        "The queue runner isn't running; start it with `conductor queue run`."
    };
    Ok(format!(
        "Approved {}: it will be verified and merged with your sign-off. {next}",
        approved.label()
    ))
}

/// What [`start_runner`] did. `by_agent`: the runner's launchd agent started it, not a detached
/// process of the caller.
#[derive(Debug)]
pub enum StartOutcome {
    /// A new runner process claimed the queue.
    Started { pid: u32, by_agent: bool },
    /// A live runner already holds the claim; a pending stop request and the usage hold were
    /// cleared. `cleared_hold`: a usage hold was in place, so the next launch is checked again.
    AlreadyRunning {
        pid: u32,
        heartbeat_at: Option<String>,
        cleared_hold: bool,
    },
    /// The live runner was told to stop already and hasn't exited in time, so no other started.
    StillExiting { pid: u32 },
    /// The process started, and claims the queue once the lease of the runner that died ends,
    /// in at most `secs` seconds.
    TakesOver {
        pid: u32,
        died: u32,
        secs: i64,
        by_agent: bool,
    },
    /// The process started but hadn't claimed the queue in time; see the log.
    NoClaim {
        pid: u32,
        log: std::path::PathBuf,
        by_agent: bool,
    },
}

/// What "Queue runner started" adds when the runner's launchd agent started it.
fn by_its_agent(by_agent: bool) -> &'static str {
    if by_agent {
        " by its launchd agent"
    } else {
        ""
    }
}

/// What "The queue runner" adds when the runner's launchd agent started it.
fn of_its_agent(by_agent: bool) -> &'static str {
    if by_agent {
        " of the launchd agent"
    } else {
        ""
    }
}

impl StartOutcome {
    /// The line `queue run` and `conductor_queue_run` report, and whether it is a failure.
    pub fn describe(&self) -> (String, bool) {
        match self {
            StartOutcome::Started { pid, by_agent } => {
                let by = by_its_agent(*by_agent);
                (format!("Queue runner started{by} (pid {pid})"), false)
            }
            StartOutcome::AlreadyRunning {
                pid,
                heartbeat_at,
                cleared_hold,
            } => (
                format!(
                    "Queue runner already running (pid {pid}, heartbeat {}){}",
                    heartbeat_at.as_deref().unwrap_or("unknown"),
                    if *cleared_hold {
                        "; cleared the usage hold, the next launch is checked again"
                    } else {
                        ""
                    }
                ),
                false,
            ),
            StartOutcome::StillExiting { pid } => (
                format!(
                    "The queue runner (pid {pid}) was told to stop and is still exiting; it may \
                     wait for a base check to end. Run this again once it has stopped"
                ),
                true,
            ),
            StartOutcome::TakesOver {
                pid,
                died,
                secs,
                by_agent,
            } => (
                format!(
                    "Queue runner started{} (pid {pid}); it takes over from the runner that died \
                     (pid {died}) within {secs}s",
                    by_its_agent(*by_agent)
                ),
                false,
            ),
            StartOutcome::NoClaim { pid, log, by_agent } => (
                format!(
                    "The queue runner{} (pid {pid}) hasn't claimed the queue yet; see {}",
                    of_its_agent(*by_agent),
                    log.display()
                ),
                true,
            ),
        }
    }
}

/// What `queue stop` and `conductor_queue_stop` report: the stopped runner's PID, or that
/// none is running.
pub fn stop_message(stopped: Option<u32>) -> String {
    match stopped {
        Some(pid) => format!(
            "Stop requested; the queue runner (pid {pid}) exits at its next poll. \
             Runs already started keep going. Nothing queued starts until `conductor queue run` \
             or, with its launchd agent installed, the next login; runs started outside the \
             queue still get their places in a pool. To hold the queue across a reboot, use \
             `conductor queue pause`."
        ),
        None => "No queue runner is running.".to_string(),
    }
}

/// One line describing `pause`: since when, until when, why, and whether merges finish.
pub fn describe_pause(pause: &queue::QueuePause) -> String {
    let mut line = if pause.except.is_empty() {
        String::new()
    } else {
        format!("except for {} ", pause.except.join(", "))
    };
    line.push_str(&format!("since {}", pause.since));
    if let Some(until) = &pause.until {
        line.push_str(&format!(" until {until}"));
    }
    if let Some(reason) = &pause.reason {
        line.push_str(&format!(": {reason}"));
    }
    line
}

/// `queue pause` (#4040): store the pause and say what it does. The one path the CLI and
/// `conductor_queue_pause` share. The pause is recorded as `caller`'s in `queue_actions` (#4700).
/// Returns the message to print.
pub fn pause(
    conn: &Connection,
    caller: &queue::Caller,
    request: &queue::PauseRequest,
) -> anyhow::Result<String> {
    pause_at(conn, caller, request, Utc::now())
}

/// [`pause`] at `now`.
pub fn pause_at(
    conn: &Connection,
    caller: &queue::Caller,
    request: &queue::PauseRequest,
    now: DateTime<Utc>,
) -> anyhow::Result<String> {
    let queue::QueuePaused {
        pause,
        paused,
        kept,
        unknown_except,
    } = queue::pause_queue_reporting(conn, request, now)?;
    queue::record_pause(conn, caller, now);
    let merges = if pause.let_merges_finish {
        "approved items still merge"
    } else {
        "approved items wait too"
    };
    let in_flight = if request.in_flight {
        "Runs in flight pause at their next step"
    } else {
        "Runs in flight keep going and are recorded"
    };
    let mut message = format!(
        "Queue paused {}. {in_flight}; {merges}; nothing new starts until `conductor queue \
         resume`{}.",
        describe_pause(&pause),
        if pause.until.is_some() {
            " or the pause ends"
        } else {
            ""
        }
    );
    if !pause.except.is_empty() {
        message.push_str(&format!(
            " {} start, go on and merge as usual, and go first in a pool's line.",
            pause.except.join(", ")
        ));
    }
    for spec in &unknown_except {
        message.push_str(&format!(
            " No queued item is {spec} yet; it is left out once it is added."
        ));
    }
    for run in &paused {
        let when = match (&run.step, run.in_effect) {
            (Some(step), false) => format!("pauses after its step '{step}' ends"),
            (Some(step), true) => format!("is paused before step '{step}'"),
            (None, false) => "pauses at its next step".to_string(),
            (None, true) => "is paused".to_string(),
        };
        message.push_str(&format!("\nRun {} {when}.", run.run_id));
    }
    for run in &kept {
        message.push_str(&format!(
            "\nRun {} was paused already by {}; `queue resume` leaves it paused.",
            run.run_id, run.by
        ));
    }
    if !runner::runner_status(conn)?.running {
        message.push_str(" No queue runner is running; the pause applies when one starts.");
    }
    Ok(message)
}

/// `queue resume` (#4040): end the pause. The one path the CLI and `conductor_queue_resume`
/// share. A resume that ended a pause or resumed runs is recorded as `caller`'s in
/// `queue_actions` (#4700); one of a queue that wasn't paused is no action. Returns the message to
/// print.
pub fn resume(conn: &Connection, caller: &queue::Caller) -> anyhow::Result<String> {
    resume_at(conn, caller, Utc::now())
}

/// [`resume`] at `now`.
pub fn resume_at(
    conn: &Connection,
    caller: &queue::Caller,
    now: DateTime<Utc>,
) -> anyhow::Result<String> {
    let resumed = queue::resume_queue_reporting(conn, now)?;
    if resumed.pause.is_some() || !resumed.resumed_runs.is_empty() {
        queue::record_resume(conn, caller, now);
    }
    let mut message = match &resumed.pause {
        Some(pause) => format!(
            "Queue resumed (it was paused {}); the runner's next poll starts the next item.",
            describe_pause(pause)
        ),
        None => "The queue wasn't paused.".to_string(),
    };
    if !resumed.resumed_runs.is_empty() {
        message.push_str(&format!(
            " Resumed the runs the pause paused, before anything new starts: {}.",
            resumed.resumed_runs.join(", ")
        ));
    }
    message.push_str(&failed_runs_note(&resumed.failed_runs));
    Ok(message)
}

/// What `queue resume` adds for the runs it couldn't resume (#3911): empty when there are none.
fn failed_runs_note(failed_runs: &[queue::FailedResume]) -> String {
    if failed_runs.is_empty() {
        return String::new();
    }
    let failed: Vec<String> = failed_runs
        .iter()
        .map(|f| format!("{} ({})", f.run_id, f.error))
        .collect();
    format!(
        " Couldn't resume these runs, which stay paused; run `conductor queue resume` again to \
         retry them: {}.",
        failed.join(", ")
    )
}

/// The note `queue run` adds while the queue is paused, so starting the runner doesn't look
/// like it resumes the queue.
pub fn paused_note(conn: &Connection) -> anyhow::Result<Option<String>> {
    paused_note_at(conn, Utc::now())
}

/// [`paused_note`] at `now`.
pub fn paused_note_at(conn: &Connection, now: DateTime<Utc>) -> anyhow::Result<Option<String>> {
    Ok(queue::read_pause_at(conn, now)?.map(|p| {
        format!(
            "The queue is paused {}; nothing new starts until `conductor queue resume`.",
            describe_pause(&p)
        )
    }))
}

/// "1 place", "2 places".
fn places(n: u32) -> String {
    if n == 1 {
        "1 place".to_string()
    } else {
        format!("{n} places")
    }
}

/// `queue pool list` (#4038): per pool its size and where it comes from, then who has a place and
/// who waits for one, the next one first.
pub fn render_pools(pools: &[PoolView]) -> String {
    if pools.is_empty() {
        return "No pools yet: the queue runner records them when it first starts (`conductor \
                queue run`)."
            .to_string();
    }
    pools
        .iter()
        .map(|pool| render_pool(pool, &[]))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `queue pool list` (#4086): [`render_pools`], with each waiter's rank and stage (#4227) and the
/// workflows that use each pool, then those whose pool nobody has used yet and those that take no
/// place, then the running steps in no pool (#4189).
pub fn render_overview(overview: &PoolOverview) -> String {
    let used_by = |key: &str| -> Vec<&Assignment> {
        let uses = |a: &&Assignment| a.pool.as_deref().is_some_and(|pool| shown_key(pool) == key);
        overview.assignments.iter().filter(uses).collect()
    };
    let pools = &overview.pools.pools;
    let mut lines = Vec::new();
    if pools.is_empty() {
        lines.push(render_pools(pools));
    }
    for pool in pools {
        lines.push(render_pool(pool, &overview.waiter_ranks));
        lines.extend(used_by(pool.key.as_str()).into_iter().map(describe_use));
    }
    let mut unused: Vec<String> = overview
        .assignments
        .iter()
        .filter_map(|a| a.pool.as_deref())
        .map(shown_key)
        .filter(|key| !pools.iter().any(|pool| pool.key.as_str() == key))
        .collect();
    unused.sort();
    unused.dedup();
    for key in unused {
        lines.push(format!("{key}: not used yet"));
        lines.extend(used_by(&key).into_iter().map(describe_use));
    }
    let no_pool: Vec<String> = overview
        .assignments
        .iter()
        .filter(|a| a.pool.is_none())
        .map(describe_use)
        .collect();
    if !no_pool.is_empty() {
        lines.push("no pool:".to_string());
        lines.extend(no_pool);
    }
    let unpooled = &overview.pools.unpooled;
    if !unpooled.is_empty() {
        lines.push("Unpooled (running, no pool):".to_string());
        lines.extend(unpooled.iter().map(describe_unpooled));
    }
    lines.join("\n")
}

/// `  alpha#41 (ticket-to-pr) at verify since <time>`, as a holder is named.
fn describe_unpooled(step: &UnpooledStep) -> String {
    format!("  {} at {} since {}", step.label(), step.step, step.since)
}

/// The pool of an assignment as the list names it: one per repo and base branch is the pattern
/// that sizes them all.
fn shown_key(pool: &str) -> String {
    match pool.split_once('{') {
        Some((before, _)) => format!("{before}*"),
        None => pool.to_string(),
    }
}

/// `  used by: review-pr runs started outside the queue (set live until …)`.
fn describe_use(assignment: &Assignment) -> String {
    let source = match (assignment.source, &assignment.until) {
        (Source::BuiltIn, _) => "built in".to_string(),
        (Source::Config, _) => "config".to_string(),
        (Source::Live, None) => "set live".to_string(),
        (Source::Live, Some(until)) => format!("set live until {until}"),
    };
    format!("  used by: {} ({source})", assignment.runs_in_words())
}

/// `queue pool assign` (#4086). The one path the CLI and `conductor_queue_pool_assign` share.
pub fn assign_pool(
    conn: &Connection,
    config: &Config,
    request: &AssignRequest,
) -> CoreResult<Assigned> {
    assignments::assign(conn, &config.queue, request, Utc::now())
}

/// `queue pool unassign` (#4086). The one path the CLI and `conductor_queue_pool_unassign` share.
pub fn unassign_pool(
    conn: &Connection,
    config: &Config,
    workflow: &str,
    repo: Option<&str>,
    runs: Option<RunsChoice>,
) -> CoreResult<Unassigned> {
    assignments::unassign(conn, &config.queue, workflow, repo, runs, Utc::now())
}

/// A pool, its holders and its waiters, each waiter with where it stands among `ranks`.
fn render_pool(pool: &PoolView, ranks: &[WaiterRank]) -> String {
    let each = if pool.is_pattern { " each" } else { "" };
    let size = match &pool.size {
        PoolCapacity::Limited { places: n, .. } => places(*n),
        PoolCapacity::Unlimited | PoolCapacity::External => "no limit".to_string(),
        // Nothing sizes it any more, so it has no places.
        PoolCapacity::NotConfigured => places(0),
        // A kind this conductor doesn't know: shown without a size, as runkon asks.
        _ => "size unknown".to_string(),
    };
    let mut out = format!("{}: {size}{each} ({})", pool.key, size_source(pool));
    for holder in &pool.holders {
        let holder = if matches!(pool.size, PoolCapacity::External) {
            describe_external_holder(holder)
        } else {
            describe_holder(holder)
        };
        out.push_str(&format!("\n  has a place: {holder}"));
    }
    for waiter in &pool.waiters {
        let rank = ranks
            .iter()
            .find(|r| r.pool == pool.key.as_str() && r.holder == waiter.holder);
        let stands = rank.map(describe_rank).unwrap_or_default();
        out.push_str(&format!("\n  waits: {}{stands}", describe_holder(waiter)));
    }
    out
}

/// `, rank 0 (merge)`, `, outside` or `, gate`: where a waiter stands in line (#4227).
fn describe_rank(rank: &WaiterRank) -> String {
    match (rank.key, rank.rank) {
        (Some(key @ (WaiterKey::Outside | WaiterKey::Gate | WaiterKey::BranchSuites)), _) => {
            format!(", {key}")
        }
        (Some(key), Some(n)) => format!(", rank {n} ({key})"),
        (None, Some(n)) => format!(", rank {n}"),
        (Some(key), None) => format!(", {key}"),
        (None, None) => String::new(),
    }
}

/// Where `pool`'s size comes from: the config, or set live, and by which pattern. An unlimited pool
/// has none.
fn size_source(pool: &PoolView) -> String {
    if matches!(pool.size, PoolCapacity::Unlimited | PoolCapacity::External) {
        return "built in".to_string();
    }
    let Some(by) = &pool.sized_by else {
        return "nothing sizes it any more".to_string();
    };
    let from = if by.key == pool.key {
        String::new()
    } else {
        format!(", from `{}`", by.key)
    };
    match &pool.size {
        PoolCapacity::Limited { live: None, .. } => format!("config{from}"),
        PoolCapacity::Limited {
            live: Some(LiveCapacity { until, .. }),
            default,
            ..
        } => {
            let until = until.map(|until| until.to_rfc3339());
            set_live(until.as_deref(), &from, *default)
        }
        // Handled above.
        PoolCapacity::Unlimited | PoolCapacity::External => "built in".to_string(),
        PoolCapacity::NotConfigured => "nothing sizes it any more".to_string(),
        // A kind this conductor doesn't know: name only what sizes it.
        _ => format!("sized by `{}`", by.key),
    }
}

/// A size set live in words: when it ends, the pattern it is `from` and the config's size.
fn set_live(until: Option<&str>, from: &str, config: Option<u32>) -> String {
    let until = until
        .map(|until| format!(" until {until}"))
        .unwrap_or_default();
    let config = config.map(|n| format!("; config: {n}")).unwrap_or_default();
    format!("set live{until}{from}{config}")
}

/// A holder of the `external` pool, with what its step waits on (#4274), as its queue item says it.
fn describe_external_holder(view: &HolderView) -> String {
    format!(
        "{} {} since {}",
        view.label,
        external_wait_text(view.holder.part()),
        view.since.to_rfc3339()
    )
}

/// `queue pool set` (#4038): give the pool or pattern `key` `capacity` places, for as long as
/// `for_` says. Returns the message to print. For the agents' pool it ends with the usage
/// reading, asked of `prober` when the stored one is old.
pub fn set_pool(
    conn: &Connection,
    config: &Config,
    key: &str,
    capacity: u32,
    for_: Option<&str>,
    prober: &dyn UsageProber,
) -> anyhow::Result<String> {
    set_pool_at(conn, config, key, capacity, for_, prober, Utc::now())
}

/// [`set_pool`] at `now`.
pub fn set_pool_at(
    conn: &Connection,
    config: &Config,
    key: &str,
    capacity: u32,
    for_: Option<&str>,
    prober: &dyn UsageProber,
    now: DateTime<Utc>,
) -> anyhow::Result<String> {
    let ops = pools::open_pools_of(conn)?;
    let set = pools::set_pool_size(&ops, key, capacity, for_, now)?;
    let key = key.trim();
    let mut message = if capacity == 0 {
        format!("`{key}` is held: nobody gets a new place in it.")
    } else {
        format!("`{key}` has {} now.", places(capacity))
    };
    message.push_str(if for_.is_some() {
        " The size ends by itself."
    } else {
        " The size stays until `conductor queue pool reset`."
    });
    message.push_str(&after_a_change(conn, &set.pools, now)?);
    if pools::is_agent_pool(key) {
        // The size is set already, so a reading that fails is only a note.
        let reading = usage_report_with_estimate(conn, &config.usage, now, ProbeMode::Auto, prober);
        message.push_str(&match reading {
            Ok(report) => format!("\n{}", render_usage_text(&report, now)),
            Err(e) => format!("\nNo usage reading: {e}"),
        });
    }
    Ok(message)
}

/// `queue pool reset` (#4038): give the pool or pattern `key` its size from the config back.
/// Returns the message to print.
pub fn reset_pool(conn: &Connection, key: &str) -> anyhow::Result<String> {
    reset_pool_at(conn, key, Utc::now())
}

/// [`reset_pool`] at `now`.
pub fn reset_pool_at(conn: &Connection, key: &str, now: DateTime<Utc>) -> anyhow::Result<String> {
    let ops = pools::open_pools_of(conn)?;
    let reset = pools::reset_pool_size(&ops, key, now)?;
    let key = key.trim();
    let mut message = if reset.had_override {
        format!("`{key}` has its size from the config again.")
    } else {
        // The size may be that of the pattern over it.
        let by = reset.pools.first().and_then(|pool| {
            let by = pool.sized_by.as_ref()?;
            let live = matches!(pool.size, PoolCapacity::Limited { live: Some(_), .. });
            (live && by.key != pool.key).then_some(&by.key)
        });
        match by {
            Some(by) => format!(
                "`{key}` had no live size of its own: it has that of `{by}` (`conductor queue pool \
                 reset '{by}'`)."
            ),
            None => format!("`{key}` had no live size."),
        }
    };
    message.push_str(&after_a_change(conn, &reset.pools, now)?);
    Ok(message)
}

/// What follows the first line of a change: the pools it touched, as they are now, and what the
/// change waits for, at `now`.
fn after_a_change(
    conn: &Connection,
    pools: &[PoolView],
    now: DateTime<Utc>,
) -> anyhow::Result<String> {
    let mut text = String::new();
    if !pools.is_empty() {
        text.push_str(&format!("\n{}", render_pools(pools)));
    }
    for pool in pools {
        let holders = u32::try_from(pool.holders.len()).unwrap_or(u32::MAX);
        if pools::limit_of(&pool.size).is_some_and(|limit| holders > limit) {
            text.push_str(&format!(
                "\n`{}` has more holders ({holders}) than places: each keeps its place until it is done.",
                pool.key
            ));
        }
    }
    let alive = conductor_core::process_utils::pid_is_alive;
    if !runner::runner_status_with(conn, now, &alive)?.running {
        text.push_str(
            "\nNo queue runner is running; queued items use the size once one starts (`conductor \
             queue run`).",
        );
    }
    Ok(text)
}

/// The line `queue status` has for a pool whose size was set live.
pub fn describe_live_size(size: &LivePoolSize) -> String {
    let pool = &size.pool;
    // Quoted, because the shell expands a pattern's `*`.
    let key = if pool.contains('*') {
        format!("'{pool}'")
    } else {
        pool.clone()
    };
    format!(
        "Pool {pool}: {}, {} (`conductor queue pool reset {key}`)",
        places(size.capacity),
        set_live(size.until.as_deref(), "", size.default_capacity)
    )
}

/// How long to wait for a started runner to claim the queue, and for one that was told to stop
/// to exit.
const CLAIM_WAIT: Duration = Duration::from_secs(10);

/// How often [`start_runner`] looks while it waits.
const CLAIM_POLL: Duration = Duration::from_millis(200);

/// Start the runner, unless one is live: then withdraw a pending stop, clear the usage hold and
/// report it. A live one that was told to stop already exits whatever is withdrawn, so a new one
/// starts once it has. A new runner clears the hold when it claims the queue. The one path
/// `conductor queue run` and `conductor_queue_run` share.
///
/// When the runner's launchd agent is installed for the caller's database, the agent starts it
/// (#4597), so there is one way for the runner to run, on the installed build. Otherwise it is
/// `exe`, detached.
pub fn start_runner(
    conn: &Connection,
    config: &Config,
    exe: &Path,
) -> anyhow::Result<StartOutcome> {
    let mut agent = None;
    if let Some(db) = conductor_core::db::connection_db_path(conn) {
        if let Some(installed) = system_runner_agent()? {
            if installed.serves(&db)? {
                agent = Some(installed);
            }
        }
    }
    start_runner_with(conn, config, exe, agent.as_ref(), CLAIM_WAIT, &Utc::now)
}

/// [`start_runner`] with the runner's launchd `agent`, if any, waiting up to `claim_wait` for a
/// new runner to claim the queue and reading the time from `clock` each time it looks at the
/// runner.
pub fn start_runner_with(
    conn: &Connection,
    config: &Config,
    exe: &Path,
    agent: Option<&QueueRunnerService>,
    claim_wait: Duration,
    clock: &dyn Fn() -> DateTime<Utc>,
) -> anyhow::Result<StartOutcome> {
    let alive = conductor_core::process_utils::pid_is_alive;
    let status_now = || runner::runner_status_with(conn, clock(), &alive);
    let mut status = status_now()?;
    if let (true, Some(pid)) = (status.running, status.pid) {
        match runner::withdraw_stop_at(conn, clock())? {
            StopWithdrawn::GoesOn => {
                let cleared_hold = runner::clear_holds_at(conn, clock())?;
                return Ok(StartOutcome::AlreadyRunning {
                    pid,
                    heartbeat_at: status.heartbeat_at,
                    cleared_hold,
                });
            }
            StopWithdrawn::Exiting => match wait_for_exit(conn, pid, claim_wait, clock)? {
                Some(stopped) => status = stopped,
                None => return Ok(StartOutcome::StillExiting { pid }),
            },
        }
    }
    let dead = dead_runner(&status, config, clock());
    let log = runner_path(conductor_core::config::conductor_dir());
    let by_agent = agent.is_some();
    let pid = match agent {
        Some(agent) => agent.start()?,
        None => {
            let db_path = conductor_core::db::connection_db_path(conn);
            spawn_queue_runner(exe, db_path.as_deref(), &log)?
        }
    };
    if let Some((died, secs)) = dead {
        return Ok(StartOutcome::TakesOver {
            pid,
            died,
            secs,
            by_agent,
        });
    }

    let claimed = runner::poll_until(claim_wait, CLAIM_POLL, || {
        Ok(status_now()?.held_by(pid).then_some(()))
    })?;
    Ok(match claimed {
        Some(()) => StartOutcome::Started { pid, by_agent },
        None => StartOutcome::NoClaim { pid, log, by_agent },
    })
}

/// Wait up to `limit` for the runner `pid` to give the queue up, reading the time from `clock`.
/// Its state then, or `None` when it still has it.
fn wait_for_exit(
    conn: &Connection,
    pid: u32,
    limit: Duration,
    clock: &dyn Fn() -> DateTime<Utc>,
) -> anyhow::Result<Option<RunnerStatus>> {
    Ok(runner::wait_for_runner_exit(
        conn, pid, limit, CLAIM_POLL, clock,
    )?)
}

/// The process ID of a runner that died without giving its lease up, and how many seconds that
/// lease may still last at `now`. Nobody else can be the runner before it ends.
fn dead_runner(status: &RunnerStatus, config: &Config, now: DateTime<Utc>) -> Option<(u32, i64)> {
    if status.running {
        return None;
    }
    let heartbeat = DateTime::parse_from_rfc3339(status.heartbeat_at.as_deref()?).ok()?;
    let lease = i64::try_from(runner::runner_lease_secs(config)).ok()?;
    let left = lease - (now - heartbeat.with_timezone(&Utc)).num_seconds();
    Some((status.pid?, left)).filter(|(_, left)| *left > 0)
}

/// `exe queue run --foreground` on the database `db_path`, without
/// [`run_env::DROPPED_FOR_RUNS`](crate::run_env::DROPPED_FOR_RUNS): the runner isn't an agent,
/// also when the MCP server or an agent's shell starts it (#3999), and its runs build in their own
/// worktree's `target/` (#4673).
fn runner_command(exe: &Path, db_path: Option<&Path>) -> Command {
    let mut cmd = Command::new(exe);
    cmd.args(["queue", "run", "--foreground"]);
    crate::run_env::remove_from(&mut cmd);
    if let Some(db) = db_path {
        cmd.env("CONDUCTOR_DB_PATH", db);
    }
    cmd
}

/// Exec `exe queue run --foreground` in a new session, with its output appended to `log`,
/// and return its PID. `db_path` is the database the caller has open, so the runner works on
/// the same one.
fn spawn_queue_runner(exe: &Path, db_path: Option<&Path>, log: &Path) -> anyhow::Result<u32> {
    if let Some(dir) = log.parent() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("failed to create {}", dir.display()))?;
    }
    let out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .with_context(|| format!("failed to open {}", log.display()))?;
    let err = out.try_clone()?;
    let mut cmd = runner_command(exe, db_path);
    cmd.stdin(Stdio::null()).stdout(out).stderr(err);
    // SAFETY: setsid() is async-signal-safe, which is all pre_exec allows.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to start {}", exe.display()))?;
    let pid = child.id();
    // Reap the child if this process outlives it (the MCP server does).
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(pid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use conductor_core::server_service::{Installed, RunState, ServiceManager, ServiceSpec};
    use conductor_core::test_helpers::queue_fixture as fx;
    use conductor_core::test_helpers::t0;
    use std::time::Instant;

    #[test]
    fn the_runner_is_started_without_claudecode_or_a_target_dir() {
        let cmd = runner_command(Path::new("/bin/conductor"), Some(Path::new("/tmp/c.db")));
        let envs: Vec<_> = cmd.get_envs().collect();
        for name in [
            queue::actor::AGENT_ENV,
            "CARGO_TARGET_DIR",
            "CARGO_BUILD_TARGET_DIR",
        ] {
            assert!(
                envs.contains(&(std::ffi::OsStr::new(name), None)),
                "{name}: {envs:?}"
            );
        }
        assert!(envs.contains(&(
            std::ffi::OsStr::new("CONDUCTOR_DB_PATH"),
            Some(std::ffi::OsStr::new("/tmp/c.db"))
        )));
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, ["queue", "run", "--foreground"]);
    }

    #[test]
    fn queue_resume_names_the_runs_it_could_not_resume_and_says_to_retry() {
        assert_eq!(failed_runs_note(&[]), "");
        let note = failed_runs_note(&[queue::FailedResume {
            run_id: "01RUN".into(),
            error: "no engine".into(),
        }]);
        assert!(note.contains("01RUN (no engine)"), "{note}");
        assert!(note.contains("conductor queue resume"), "{note}");
    }

    #[test]
    fn describe_reports_each_outcome_and_which_ones_fail() {
        let (msg, failed) = StartOutcome::Started {
            pid: 7,
            by_agent: false,
        }
        .describe();
        assert_eq!(
            (msg.as_str(), failed),
            ("Queue runner started (pid 7)", false)
        );
        let (msg, failed) = StartOutcome::Started {
            pid: 7,
            by_agent: true,
        }
        .describe();
        assert_eq!(
            (msg.as_str(), failed),
            ("Queue runner started by its launchd agent (pid 7)", false)
        );

        let running = |heartbeat_at| StartOutcome::AlreadyRunning {
            pid: 8,
            heartbeat_at,
            cleared_hold: false,
        };
        let (msg, failed) = running(Some("2026-12-03T10:00:00Z".into())).describe();
        assert_eq!(
            msg,
            "Queue runner already running (pid 8, heartbeat 2026-12-03T10:00:00Z)"
        );
        assert!(!failed);
        let (msg, failed) = running(None).describe();
        assert!(msg.ends_with("heartbeat unknown)"), "{msg}");
        assert!(!failed);
        let (msg, failed) = StartOutcome::AlreadyRunning {
            pid: 8,
            heartbeat_at: None,
            cleared_hold: true,
        }
        .describe();
        assert!(
            msg.ends_with("; cleared the usage hold, the next launch is checked again"),
            "{msg}"
        );
        assert!(!failed);

        let (msg, failed) = StartOutcome::NoClaim {
            pid: 9,
            log: "/tmp/q.log".into(),
            by_agent: false,
        }
        .describe();
        assert!(msg.contains("pid 9") && msg.contains("/tmp/q.log"), "{msg}");
        assert!(failed);

        let (msg, failed) = StartOutcome::StillExiting { pid: 10 }.describe();
        assert!(msg.contains("pid 10") && msg.contains("exiting"), "{msg}");
        assert!(failed);

        let takes_over = StartOutcome::TakesOver {
            pid: 12,
            died: 11,
            secs: 40,
            by_agent: false,
        };
        assert_eq!(
            takes_over.describe(),
            (
                "Queue runner started (pid 12); it takes over from the runner that died (pid 11) \
                 within 40s"
                    .to_string(),
                false
            )
        );
    }

    #[test]
    fn a_live_runner_is_reported_with_its_stop_and_hold_withdrawn() {
        use conductor_core::test_helpers::create_test_conn;

        let conn = create_test_conn();
        let pid = std::process::id();
        queue::seed_runner(&conn, pid, "0.35.0 abc1234", chrono::Duration::hours(1));
        let until = t0() + chrono::Duration::hours(1);
        queue::seed_usage_hold(&conn, until, "the window is full");
        assert_eq!(runner::request_stop_at(&conn, t0()).unwrap(), Some(pid));

        // Never started: a live runner is there.
        let exe = Path::new("/nonexistent/conductor-under-test");
        let config = Config::default();
        let outcome = start_runner_with(&conn, &config, exe, None, CLAIM_WAIT, &t0).unwrap();
        assert!(
            matches!(
                outcome,
                StartOutcome::AlreadyRunning {
                    pid: live,
                    cleared_hold: true,
                    ..
                } if live == pid
            ),
            "{outcome:?}"
        );
        let alive = conductor_core::process_utils::pid_is_alive;
        let status = runner::runner_status_with(&conn, t0(), &alive).unwrap();
        assert!(status.running);
        assert_eq!(status.build.as_deref(), Some("0.35.0 abc1234"));
        assert_eq!(status.stop_requested_at, None);
        assert_eq!(status.admission_hold_until, None);
    }

    /// The runner's launchd agent, installed, whose start is a runner with this test's pid that
    /// claims the queue of the database `db`. It counts its starts.
    struct FakeAgent {
        db: std::path::PathBuf,
        pid: std::cell::Cell<Option<u32>>,
        starts: std::rc::Rc<std::cell::Cell<u32>>,
    }

    impl ServiceManager for FakeAgent {
        fn definition_path(&self) -> std::path::PathBuf {
            self.db
                .with_file_name("com.devinrosen.conductor-queue.plist")
        }
        fn installed(&self) -> CoreResult<Option<Installed>> {
            Ok(Some(Installed::default()))
        }
        fn state(&self) -> CoreResult<RunState> {
            Ok(RunState {
                loaded: true,
                pid: self.pid.get(),
                definition: None,
            })
        }
        fn install(&self, _: &ServiceSpec, _: bool) -> CoreResult<Option<std::path::PathBuf>> {
            unreachable!("queue run doesn't install the agent")
        }
        fn remove(&self) -> CoreResult<()> {
            unreachable!("queue run doesn't remove the agent")
        }
        fn restart(&self) -> CoreResult<()> {
            self.starts.set(self.starts.get() + 1);
            let pid = std::process::id();
            let conn = conductor_core::db::open_database(&self.db)?;
            queue::seed_runner(&conn, pid, "0.56.0 agent", chrono::Duration::hours(1));
            self.pid.set(Some(pid));
            Ok(())
        }
        fn reload_commands(&self) -> [String; 2] {
            unreachable!("queue run loads nothing")
        }
        fn job_of(&self, _: u32) -> Option<String> {
            None
        }
    }

    /// `queue run` with the agent installed starts it, and no process of its own (#4597).
    #[test]
    fn an_installed_agent_is_started_and_nothing_is_spawned() {
        let (db, conn) = conductor_core::test_helpers::TestDb::open();
        let starts = std::rc::Rc::new(std::cell::Cell::new(0));
        let manager = FakeAgent {
            db: db.path().to_path_buf(),
            pid: std::cell::Cell::new(None),
            starts: std::rc::Rc::clone(&starts),
        };
        let home = db.path().parent().unwrap();
        let [stop, claim, poll] = [1000, 5000, 10].map(Duration::from_millis);
        let agent = QueueRunnerService::new(Box::new(manager), home, home);
        let agent = agent.with_waits(stop, claim, poll);

        // Starting it would fail: there is no such program.
        let exe = Path::new("/nonexistent/conductor-under-test");
        let config = Config::default();
        let wait = Duration::from_secs(5);
        let outcome = start_runner_with(&conn, &config, exe, Some(&agent), wait, &t0).unwrap();
        let me = std::process::id();
        assert!(
            matches!(
                outcome,
                StartOutcome::Started { pid, by_agent: true } if pid == me
            ),
            "{outcome:?}"
        );
        assert_eq!(starts.get(), 1);
        assert_eq!(
            outcome.describe().0,
            format!("Queue runner started by its launchd agent (pid {me})")
        );

        // It runs now: a second `queue run` reports it, and starts nothing.
        let outcome = start_runner_with(&conn, &config, exe, Some(&agent), wait, &t0).unwrap();
        assert!(
            matches!(outcome, StartOutcome::AlreadyRunning { pid, .. } if pid == me),
            "{outcome:?}"
        );
        assert_eq!(starts.get(), 1);
    }

    /// Without the agent, `queue run` starts a detached process of its own, as before (#4597).
    #[test]
    fn without_an_agent_a_detached_runner_is_started() {
        use conductor_core::test_helpers::create_test_conn;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let ran = dir.path().join("ran");
        let exe = dir.path().join("conductor-stub");
        let script = format!("#!/bin/sh\necho \"$*\" > '{}'\n", ran.display());
        std::fs::write(&exe, script).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let conn = create_test_conn();

        let config = Config::default();
        let outcome = start_runner_with(&conn, &config, &exe, None, Duration::ZERO, &t0).unwrap();
        assert!(
            matches!(
                outcome,
                StartOutcome::NoClaim {
                    by_agent: false,
                    ..
                }
            ),
            "{outcome:?}"
        );
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut got = String::new();
        while got.is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            got = std::fs::read_to_string(&ran).unwrap_or_default();
        }
        assert_eq!(got, "queue run --foreground\n");
    }

    #[test]
    fn waiting_for_an_exit_ends_with_it_or_at_the_limit() {
        use conductor_core::test_helpers::create_test_conn;

        let conn = create_test_conn();
        let pid = std::process::id();
        queue::seed_runner(&conn, pid, "test", chrono::Duration::hours(1));
        assert!(wait_for_exit(&conn, pid, Duration::ZERO, &t0)
            .unwrap()
            .is_none());
        queue::stop_seeded_runner(&conn);
        let stopped = wait_for_exit(&conn, pid, Duration::ZERO, &t0)
            .unwrap()
            .unwrap();
        assert!(!stopped.running);
    }

    #[test]
    fn only_a_dead_runner_with_time_left_on_its_lease_is_waited_for() {
        let now = t0();
        let config = Config::default();
        let lease = i64::try_from(runner::runner_lease_secs(&config)).unwrap();
        let at = |ago: i64, running: bool, pid: Option<u32>| RunnerStatus {
            running,
            pid,
            heartbeat_at: Some((now - chrono::Duration::seconds(ago)).to_rfc3339()),
            ..RunnerStatus::default()
        };
        assert_eq!(
            dead_runner(&at(5, false, Some(7)), &config, now),
            Some((7, lease - 5))
        );
        assert_eq!(dead_runner(&at(lease, false, Some(7)), &config, now), None);
        assert_eq!(dead_runner(&at(5, true, Some(7)), &config, now), None);
        // It stopped, and gave its process ID up.
        assert_eq!(dead_runner(&at(5, false, None), &config, now), None);
        assert_eq!(dead_runner(&RunnerStatus::default(), &config, now), None);
    }

    /// Counts its calls, and has no reading.
    #[derive(Default)]
    struct NoReading(std::cell::Cell<u32>);

    impl UsageProber for NoReading {
        fn probe(&self) -> CoreResult<conductor_core::usage::UsageReading> {
            self.0.set(self.0.get() + 1);
            Err(conductor_core::error::ConductorError::InvalidInput(
                "claude isn't there".into(),
            ))
        }
    }

    /// The contract fixture with its pools: `agent` has one place, set live, with one holder and
    /// one waiter, and the runner is live.
    fn pools_db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("conductor.db");
        let conn = conductor_core::test_helpers::open_test_db_file(&db);
        let fixture = fx::seed(&conn);
        fx::pools(&conn, &fixture);
        (dir, conn)
    }

    fn set(conn: &Connection, key: &str, capacity: u32, for_: Option<&str>) -> (String, u32) {
        let prober = NoReading::default();
        let config = Config::default();
        let text = set_pool_at(conn, &config, key, capacity, for_, &prober, t0()).unwrap();
        (text, prober.0.get())
    }

    #[test]
    fn the_pool_list_shows_sizes_holders_and_waiters() {
        let (_dir, conn) = pools_db();
        let ops = pools::open_pools_of(&conn).unwrap();
        let text = render_pools(&pools::list_pools(&ops, t0()).unwrap().pools);
        for part in [
            "agent: 1 place (set live until ",
            "; config: 2)\n  has a place: alpha#5 (ticket-to-pr) at implement since ",
            "\n  waits: alpha#7 (ticket-to-pr) at implement since ",
            "\ncheck: 1 place (config)",
            "\nmerge:*: 1 place each (config)",
            "\nmerge:alpha/main: 1 place (config, from `merge:*`)\n  has a place: alpha#10 at merge",
        ] {
            assert!(text.contains(part), "{part:?} in {text}");
        }
        assert!(render_pools(&[]).contains("`conductor queue run`"));
    }

    /// A pool `key` of `size`, sized by `sized_by`, with no holders, as runkon's JSON gives it.
    fn view_of(key: &str, size: serde_json::Value, sized_by: Option<&str>) -> PoolView {
        // A key's id has its `/` encoded, as runkon writes it.
        let id = |key: &str| key.replace('/', "~2F");
        let sized_by = sized_by.map(|by| serde_json::json!({ "id": id(by), "key": by }));
        serde_json::from_value(serde_json::json!({
            "id": id(key),
            "key": key,
            "is_pattern": key.ends_with('*'),
            "size": size,
            "sized_by": sized_by,
            "holders": [],
            "waiters": [],
        }))
        .unwrap()
    }

    /// The first line of `queue pool list` for each kind of size. Each expected line is what the
    /// version before `size` printed from the old fields (#4636).
    #[test]
    fn the_pool_list_text_of_each_kind_of_size_is_unchanged() {
        let until = "2026-01-01T12:00:00Z";
        let until_text = until.parse::<DateTime<Utc>>().unwrap().to_rfc3339();
        let limited = |places: u32, default: Option<u32>, live| serde_json::json!({ "kind": "limited", "places": places, "default": default, "live": live });
        let cases = [
            (
                "a limited pool with a live size and a default",
                view_of(
                    "agent",
                    limited(
                        1,
                        Some(2),
                        serde_json::json!({ "places": 1, "until": until }),
                    ),
                    Some("agent"),
                ),
                format!("agent: 1 place (set live until {until_text}; config: 2)"),
            ),
            (
                "a limited pool with a live size for good and no default",
                view_of(
                    "check",
                    limited(3, None, serde_json::json!({ "places": 3, "until": null })),
                    Some("check"),
                ),
                "check: 3 places (set live)".to_string(),
            ),
            (
                "a limited pool with a live size from its pattern",
                view_of(
                    "merge:alpha/main",
                    limited(
                        0,
                        Some(1),
                        serde_json::json!({ "places": 0, "until": null }),
                    ),
                    Some("merge:*"),
                ),
                "merge:alpha/main: 0 places (set live, from `merge:*`; config: 1)".to_string(),
            ),
            (
                "a limited pool without a live size",
                view_of(
                    "check",
                    limited(2, Some(2), serde_json::Value::Null),
                    Some("check"),
                ),
                "check: 2 places (config)".to_string(),
            ),
            (
                "a limited pool sized by its pattern",
                view_of(
                    "merge:alpha/main",
                    limited(1, Some(1), serde_json::Value::Null),
                    Some("merge:*"),
                ),
                "merge:alpha/main: 1 place (config, from `merge:*`)".to_string(),
            ),
            (
                "a pattern",
                view_of(
                    "merge:*",
                    limited(1, Some(1), serde_json::Value::Null),
                    Some("merge:*"),
                ),
                "merge:*: 1 place each (config)".to_string(),
            ),
            (
                "an unlimited pool",
                view_of(
                    "steps",
                    serde_json::json!({ "kind": "unlimited" }),
                    Some("steps"),
                ),
                "steps: no limit (built in)".to_string(),
            ),
            (
                "an external pool",
                view_of(
                    "external",
                    serde_json::json!({ "kind": "external" }),
                    Some("external"),
                ),
                "external: no limit (built in)".to_string(),
            ),
            (
                "a pool nothing sizes any more",
                view_of("old", serde_json::json!({ "kind": "not_configured" }), None),
                "old: 0 places (nothing sizes it any more)".to_string(),
            ),
        ];
        for (case, view, line) in cases {
            assert_eq!(render_pool(&view, &[]), line, "{case}");
        }
    }

    #[test]
    fn the_external_pool_says_what_each_holder_waits_on() {
        let (_dir, conn) = pools_db();
        for (run, step) in [("ONE", "wait-for-pr-checks"), ("TWO", "my-deploy-wait")] {
            conductor_core::queue::give_step_an_external_place(&conn, run, step);
        }
        let ops = pools::open_pools_of(&conn).unwrap();
        let text = render_pools(&pools::list_pools(&ops, t0()).unwrap().pools);
        for part in [
            "\nexternal: no limit (built in)\n  has a place: run ",
            "run ONE waiting on GitHub: wait-for-pr-checks since ",
            "run TWO waiting on an outside source: my-deploy-wait since ",
        ] {
            assert!(text.contains(part), "{part:?} in {text}");
        }
        let prober = NoReading::default();
        let config = Config::default();
        let refused = set_pool_at(&conn, &config, "external", 2, None, &prober, t0());
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains("has no limit"), "{refused}");
        assert!(reset_pool_at(&conn, "external", t0()).is_err());
    }

    #[test]
    fn the_pool_list_shows_where_each_waiter_stands() {
        use conductor_core::queue::priority::{combine, RankKey};
        let (_dir, conn) = pools_db();
        let queue = Config::default().queue;
        let mut overview = pools::pool_overview(&conn, &queue, t0()).unwrap();
        let agent = overview
            .pools
            .pools
            .iter()
            .find(|pool| pool.key.as_str() == "agent")
            .unwrap();
        let waiter = agent.waiters[0].holder.clone();
        let holder = agent.holders[0].holder.clone();
        let ranks = &overview.waiter_ranks;
        assert_eq!(ranks.len(), 1, "{ranks:?}");
        assert_eq!(
            (ranks[0].pool.as_str(), &ranks[0].holder),
            ("agent", &waiter)
        );

        let rank = |key: Option<WaiterKey>, rank: Option<u8>| WaiterRank {
            pool: "agent".into(),
            holder: waiter.clone(),
            priority: combine(rank.unwrap_or(0), 4),
            rank,
            key,
        };
        for (stands, says) in [
            (
                rank(Some(WaiterKey::Rank(RankKey::Merge)), Some(0)),
                ", rank 0 (merge)",
            ),
            (
                rank(Some(WaiterKey::Rank(RankKey::Implement)), Some(3)),
                ", rank 3 (implement)",
            ),
            // A long wait moved it up: the rank is the one it has, the key its stage.
            (
                rank(Some(WaiterKey::Rank(RankKey::Implement)), Some(2)),
                ", rank 2 (implement)",
            ),
            (rank(Some(WaiterKey::Outside), None), ", outside"),
            (rank(Some(WaiterKey::Gate), None), ", gate"),
            (rank(None, Some(1)), ", rank 1"),
        ] {
            overview.waiter_ranks = vec![stands];
            let text = render_overview(&overview);
            let line = text
                .lines()
                .find(|line| line.starts_with("  waits: "))
                .unwrap_or_else(|| panic!("no waiter in {text}"));
            assert!(line.ends_with(says), "{says:?} at the end of {line:?}");
        }
        // A rank of another pool, or of another holder, isn't this waiter's.
        let mut other = rank(Some(WaiterKey::Gate), None);
        other.pool = "check".into();
        let mut stranger = rank(Some(WaiterKey::Gate), None);
        stranger.holder = holder;
        overview.waiter_ranks = vec![other, stranger];
        let text = render_overview(&overview);
        assert!(!text.contains(", gate"), "{text}");
    }

    #[test]
    fn only_a_size_of_the_agents_pool_comes_with_the_usage_reading() {
        let (_dir, conn) = pools_db();
        let (text, probes) = set(&conn, "merge:alpha/main", 2, Some("1h"));
        assert!(text.starts_with("`merge:alpha/main` has 2 places now. The size ends by itself."));
        assert_eq!(probes, 0);

        // Nothing is stored, so the reading is asked for. Without one the size is still set.
        let (text, probes) = set(&conn, "agent", 3, None);
        assert!(
            text.contains("agent: 3 places (set live; config: 2)"),
            "{text}"
        );
        assert!(!text.contains("No queue runner"), "{text}");
        assert_eq!(probes, 1);
    }

    #[test]
    fn a_held_pool_says_that_its_holders_keep_their_places() {
        let (_dir, conn) = pools_db();
        let (text, _) = set(&conn, "agent", 0, None);
        assert!(text.starts_with("`agent` is held"), "{text}");
        assert!(text.contains("more holders (1) than places"), "{text}");

        fx::stop_runner(&conn);
        let text = reset_pool_at(&conn, "agent", t0()).unwrap();
        assert!(text.contains("size from the config again"), "{text}");
        assert!(text.contains("No queue runner is running"), "{text}");
    }

    #[test]
    fn a_reset_of_nothing_names_the_pattern_with_the_live_size() {
        let (_dir, conn) = pools_db();
        let text = reset_pool_at(&conn, "check", t0()).unwrap();
        assert!(text.starts_with("`check` had no live size."), "{text}");
        set(&conn, "merge:*", 2, None);
        let text = reset_pool_at(&conn, "merge:alpha/main", t0()).unwrap();
        assert!(text.contains("reset 'merge:*'"), "{text}");
    }

    #[test]
    fn stop_message_names_the_pid_or_says_none_is_running() {
        let msg = stop_message(Some(42));
        assert!(msg.contains("pid 42") && msg.contains("Runs already started keep going"));
        assert!(msg.contains("Nothing queued starts until `conductor queue run`"));
        assert_eq!(stop_message(None), "No queue runner is running.");
    }

    #[test]
    fn the_pool_list_ends_with_the_running_steps_in_no_pool() {
        let step = |repo: Option<&str>, ticket: Option<&str>| UnpooledStep {
            repo: repo.map(str::to_string),
            ticket: ticket.map(str::to_string),
            workflow: "ticket-to-pr".into(),
            run_id: "01RUN".into(),
            step: "verify-progress".into(),
            since: "2026-12-21T10:00:00Z".into(),
        };
        let mut overview = PoolOverview {
            pools: pools::PoolList {
                pools: Vec::new(),
                unpooled: Vec::new(),
            },
            assignments: Vec::new(),
            waiter_ranks: Vec::new(),
        };
        assert!(!render_overview(&overview).contains("Unpooled"));
        overview.pools.unpooled = vec![step(Some("alpha"), Some("41")), step(None, None)];
        let text = render_overview(&overview);
        assert!(
            text.ends_with(
                "Unpooled (running, no pool):\n  \
                 alpha#41 (ticket-to-pr) at verify-progress since 2026-12-21T10:00:00Z\n  \
                 ticket-to-pr at verify-progress since 2026-12-21T10:00:00Z"
            ),
            "{text}"
        );
    }

    #[test]
    fn the_pool_list_names_the_workflows_of_each_pool() {
        use conductor_core::queue::assignments::Runs;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conductor.db");
        let conn = conductor_core::test_helpers::open_test_db_file(&path);
        let config = Config::default();
        let overview = || {
            let overview = pools::pool_overview(&conn, &config.queue, t0()).unwrap();
            render_overview(&overview)
        };
        // A merge pool is named by its pattern.
        let text = overview();
        for line in [
            "merge:*",
            "  used by: verify-and-merge runs started by the queue (built in)",
            "no pool:\n  used by: all other runs started outside the queue (built in)",
        ] {
            assert!(text.contains(line), "{line:?} in {text}");
        }

        let request = AssignRequest {
            workflow: "review-pr".into(),
            pool: "reviews".into(),
            repo: None,
            runs: Some(RunsChoice::Outside),
            capacity: Some(2),
            for_: None,
        };
        let done = assign_pool(&conn, &config, &request).unwrap();
        assert_eq!(done.assigned[0].runs, Runs::Outside);
        let text = overview();
        assert!(text.contains("reviews: 2 places"), "{text}");
        let used = "  used by: review-pr runs started outside the queue (set live)";
        assert!(text.contains(used), "{text}");

        let undone = unassign_pool(&conn, &config, "review-pr", None, None).unwrap();
        assert_eq!(undone.removed.len(), 1);
        assert!(!overview().contains("review-pr"));
    }

    #[test]
    fn spawning_a_missing_binary_is_an_error_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let err = spawn_queue_runner(
            Path::new("/nonexistent/conductor-under-test"),
            None,
            &dir.path().join("logs").join("queue-runner.log"),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("failed to start"), "{err}");
        assert!(dir.path().join("logs").join("queue-runner.log").exists());
    }

    /// The runner gets the caller's database as `CONDUCTOR_DB_PATH`. What its runs then do
    /// with it is covered by `scratch_home_in_agent_step` in `tests/all/cli_tests.rs` (#3828).
    #[test]
    fn the_runner_is_started_on_the_callers_database() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("conductor-stub");
        std::fs::write(&exe, "#!/bin/sh\necho \"db=$CONDUCTOR_DB_PATH args=$*\"\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let db = dir.path().join("conductor.db");
        let log = dir.path().join("queue-runner.log");
        spawn_queue_runner(&exe, Some(&db), &log).unwrap();

        let want = format!("db={} args=queue run --foreground\n", db.display());
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut got = String::new();
        while got != want && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            got = std::fs::read_to_string(&log).unwrap();
        }
        assert_eq!(got, want);
    }

    #[test]
    fn watch_mode_names_an_old_name_of_fixes_in_config_toml_and_its_json_doesnt() {
        use conductor_core::test_helpers::create_test_conn;

        let conn = create_test_conn();
        let config: Config =
            toml::from_str("[queue.watch_modes.night]\nfix_attempts = 2\n").unwrap();
        let text = watch_mode(&conn, &config, None, None, false, &queue::Caller::person()).unwrap();
        assert!(
            text.contains(
                "config.toml uses an old name, read as `fixes`: \
                 `[queue.watch_modes.night] fix_attempts`."
            ),
            "{text}"
        );
        let json = watch_mode(&conn, &config, None, None, true, &queue::Caller::person()).unwrap();
        assert!(!json.contains("fix_attempts"), "{json}");
        let json: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(json["limits"]["fixes"], serde_json::Value::Null);

        // The new name: no note.
        let config: Config =
            toml::from_str("[queue.watch_modes.night]\nfixes = \"none\"\n").unwrap();
        let text = watch_mode(&conn, &config, None, None, false, &queue::Caller::person()).unwrap();
        assert!(!text.contains("old name"), "{text}");
    }
}
