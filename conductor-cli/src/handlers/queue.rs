use std::collections::HashMap;
use std::sync::Arc;

use anstyle::Style;
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::Connection;

use conductor_core::config::Config;
use conductor_core::db::{file_look, DatabaseFile, Look, Watcher};
use conductor_core::queue::assignments::AssignRequest;
use conductor_core::queue::outside::{self, ServeEnd};
use conductor_core::queue::runkon::{run_loop, LoopEnd};
use conductor_core::queue::runner;
use conductor_core::queue::{
    self, AddIo, AddReport, AddRequest, AddSource, GhMergeLookup, RowTone, RunnerStatus,
    StatusEntry, StatusRow,
};
use conductor_core::server_remotes::RemoteQueueText;
use conductor_core::tickets::LiveFetch;
use conductor_core::usage::ClaudeProber;

use crate::color::{self, Painter};
use crate::commands::{PoolCommands, QueueCommands};
use crate::helpers::{repo_for_dir, truncate_str};
use crate::queue_host::{start_runner, stop_message};
use crate::queue_launcher::CliQueueLauncher;

/// `queue milestone-report`, and its old name `queue report`.
fn milestone_report(
    conn: &Connection,
    config: &Config,
    args: crate::commands::MilestoneReportArgs,
) -> Result<()> {
    let crate::commands::MilestoneReportArgs {
        milestone,
        repo,
        json,
    } = args;
    let repo = match repo {
        Some(slug) => slug,
        None => repo_for_dir(conn, config, &std::env::current_dir()?)?
            .map(|repo| repo.slug)
            .context("the current directory is in no registered repo; pass --repo <slug>")?,
    };
    let report = queue::milestone_report(conn, config, &repo, &milestone, Utc::now())?
        .with_context(|| queue::nothing_to_report(&repo, &milestone))?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("{}", queue::format_report(&report));
    }
    Ok(())
}

/// What `conductor queue add` was given.
struct AddOptions {
    repo: String,
    tickets: Vec<String>,
    milestone: Option<String>,
    base: Option<String>,
    workflow: Option<String>,
    force: bool,
    force_base: bool,
    no_check: bool,
    before: Option<String>,
    after: Option<String>,
    first: bool,
    last: bool,
    after_release: Option<String>,
}

/// `conductor queue add`, with what the add asks of the outside given (`io`): the merge lookup,
/// the milestone listing, the ticket fetch and origin. A ticket the database doesn't know syncs
/// the repo's tickets once with `io.fetch`, then is added.
fn add(
    conn: &Connection,
    config: &Config,
    options: &AddOptions,
    io: &AddIo<'_>,
) -> Result<AddReport> {
    let source = match options.milestone.as_deref() {
        Some(title) => AddSource::Milestone(title),
        None => AddSource::Tickets(&options.tickets),
    };
    let request = AddRequest {
        repo: &options.repo,
        source,
        base: options.base.as_deref(),
        workflow: options.workflow.as_deref(),
        force: options.force,
        force_base: options.force_base,
        no_check: options.no_check,
        before: options.before.as_deref(),
        after: options.after.as_deref(),
        first: options.first,
        last: options.last,
        after_release: options.after_release.as_deref(),
    };
    Ok(queue::add_to_queue(conn, config, &request, io)?)
}

pub fn handle_queue(command: QueueCommands, conn: &Connection, config: &Config) -> Result<()> {
    match command {
        QueueCommands::Add {
            repo,
            tickets,
            milestone,
            base,
            workflow,
            force,
            force_base,
            no_check,
            before,
            after,
            first,
            last,
            after_release,
            release,
        } => {
            if let Some(version) = release {
                let queued = queue::release_queue::queue_release(
                    conn,
                    config,
                    &repo,
                    &version,
                    &queue::release_queue::LiveReleaseLookup,
                    Utc::now(),
                )
                .map_err(release_refusal)?;
                println!("{}", queued.text());
                return Ok(());
            }
            let options = AddOptions {
                repo,
                tickets,
                milestone,
                base,
                workflow,
                force,
                force_base,
                no_check,
                before,
                after,
                first,
                last,
                after_release,
            };
            let lookup = GhMergeLookup::new();
            let io = AddIo {
                fetch: &LiveFetch,
                ..AddIo::live(&lookup)
            };
            let report = add(conn, config, &options, &io)?;
            println!("{}", render_add_report(&report));
        }
        QueueCommands::Status {
            json,
            all,
            color,
            repo,
            base,
            open,
            brief,
            server: _,
        } => {
            let filter = queue::StatusFilter {
                repos: repo,
                base,
                open,
            };
            // An unknown repo fails before the queue is read.
            let request = StatusRequest {
                json,
                all,
                brief,
                filter: filter.resolve(conn, config)?,
            };
            let read = queue::refresh_queue(conn, config, &GhMergeLookup::new())?;
            let (entries, runner) = (read.entries, read.runner?);
            let mode = config.current_watch_mode(conn, Utc::now())?;
            let shown = render_status(
                conn,
                config,
                &request,
                entries,
                &runner,
                &mode,
                Painter::stdout(color),
            )?;
            print!("{shown}");
        }
        QueueCommands::Show { ticket, json } => {
            // Read only: no actor, and no refresh that would ask GitHub.
            let shown = queue::show_item(conn, config, &ticket, Utc::now())?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&queue::show_json(&shown))?
                );
            } else {
                println!("{}", queue::format_show(&shown));
            }
        }
        QueueCommands::Wait {
            repo,
            timeout,
            exit_on,
            ignore,
            since,
            cost_cap,
            json,
        } => {
            let mut opts = queue::QueueWaitOptions {
                repos: repo,
                timeout: timeout.map(std::time::Duration::from_secs),
                ignore,
                since,
                cost_cap,
                // An agent's under `CLAUDECODE=1`, else a person's (#4473).
                started_by: queue::Actor::from_cli(None),
                ..Default::default()
            };
            if !exit_on.is_empty() {
                opts.exit_on = exit_on;
            }
            let summary = queue::wait_for_queue(conn, config, &opts, &mut |_| {})?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&queue::wait_json(&summary))?
                );
            } else {
                print!("{}", queue::format_queue_wait(&summary));
            }
            let code = summary.outcome.exit_code();
            if code != 0 {
                use std::io::Write;
                let _ = std::io::stdout().flush();
                std::process::exit(code);
            }
        }
        QueueCommands::MilestoneReport(args) => milestone_report(conn, config, args)?,
        QueueCommands::Report(args) => {
            eprintln!("`conductor queue report` is now `conductor queue milestone-report`");
            milestone_report(conn, config, args)?
        }
        QueueCommands::Recap { since, repo, json } => {
            let now = Utc::now();
            let since = queue::parse_recap_since(since.as_deref(), now)?;
            let recap = queue::queue_recap(conn, config, since, repo.as_deref(), now)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&recap)?);
            } else {
                println!("{}", queue::format_recap(&recap));
            }
        }
        QueueCommands::Remove {
            tickets,
            release: Some(version),
        } => {
            let [repo] = tickets.as_slice() else {
                use clap::CommandFactory;
                crate::commands::Cli::command()
                    .error(
                        clap::error::ErrorKind::ArgumentConflict,
                        "--release takes the repo's slug and no tickets: \
                         conductor queue remove <repo> --release <VERSION>",
                    )
                    .exit()
            };
            let removed = queue::release_queue::unqueue_release(conn, config, repo, &version)
                .map_err(release_refusal)?;
            println!("{}", removed.text());
        }
        QueueCommands::Remove {
            tickets,
            release: None,
        } => {
            for item in queue::remove_items(conn, &tickets)? {
                println!("Removed {} from the queue", item.label());
            }
        }
        QueueCommands::Clear { repo, yes, json } => {
            let report = queue::clear(conn, config, repo.as_deref(), !yes)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("{}", render_clear_report(&report, repo.as_deref()));
            }
        }
        QueueCommands::Move {
            tickets,
            before,
            after,
            first,
            last,
        } => println!(
            "{}",
            crate::queue_host::move_tickets(
                conn,
                &tickets,
                before.as_deref(),
                after.as_deref(),
                first,
                last
            )?
        ),
        QueueCommands::Approve { ticket, actor } => {
            let actor = actor.caller(config);
            println!(
                "{}",
                crate::queue_host::approve(conn, config, &ticket, actor)?
            )
        }
        QueueCommands::Retry {
            ticket,
            from_step,
            close_as_fixed,
            start_over,
            fix_from_note,
            use_finished_run,
            after,
            max_turns,
            actor,
        } => {
            let action = if close_as_fixed {
                Some(queue::RetryAction::CloseAsFixed)
            } else if start_over {
                Some(queue::RetryAction::StartOver)
            } else if fix_from_note {
                Some(queue::RetryAction::FixFromNote)
            } else if use_finished_run {
                Some(queue::RetryAction::UseFinishedRun)
            } else {
                None
            };
            let request =
                queue::RetryRequest::new(action, from_step).map_err(anyhow::Error::msg)?;
            println!(
                "{}",
                crate::queue_host::retry(
                    conn,
                    &ticket,
                    &request,
                    after.as_deref(),
                    max_turns,
                    actor.caller(config)
                )?
            )
        }
        QueueCommands::Recheck { ticket, actor } => {
            let actor = actor.caller(config);
            println!(
                "{}",
                crate::queue_host::recheck(conn, config, &ticket, actor)?
            )
        }
        QueueCommands::Answer {
            ticket,
            body,
            body_file,
            actor,
        } => {
            let text = match (body, body_file) {
                (Some(body), _) => body,
                (None, Some(path)) => crate::helpers::read_input(&path, "the answer")?,
                (None, None) => bail!("give the answer with --body or --body-file"),
            };
            let visibility = conductor_core::private_names::GhVisibility::default_cache();
            println!(
                "{}",
                crate::queue_host::answer(
                    conn,
                    config,
                    &ticket,
                    &text,
                    actor.caller(config),
                    &queue::GhAnswerGithub,
                    &visibility
                )?
            )
        }
        QueueCommands::BranchSuites {
            repo,
            base,
            run,
            accept,
            json,
            actor,
        } => {
            let caller = actor.caller(config);
            let message =
                crate::queue_host::branch_suites(conn, config, &repo, &base, run, accept, &caller)?;
            let repo = queue::find_repo(conn, config, &repo)?;
            let status = queue::branch_suites::show(conn, &repo, &base)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else {
                if let Some(message) = message {
                    println!("{message}");
                }
                print!("{}", queue::branch_suites::format_status(&status));
            }
        }
        QueueCommands::Fixing {
            ticket,
            note,
            hours,
            clear,
            actor,
        } => {
            let actor = actor.caller(config);
            println!(
                "{}",
                crate::queue_host::fixing(conn, &ticket, note.as_deref(), hours, clear, actor)?
            )
        }
        QueueCommands::WatchMode {
            mode,
            duration,
            json,
            actor,
        } => {
            let caller = actor.caller(config);
            println!(
                "{}",
                crate::queue_host::watch_mode(
                    conn,
                    config,
                    mode.as_deref(),
                    duration.as_deref(),
                    json,
                    &caller
                )?
            )
        }
        QueueCommands::Hold {
            ticket,
            after,
            clear,
        } => println!(
            "{}",
            crate::queue_host::hold(conn, &ticket, after.as_deref(), clear)?
        ),
        QueueCommands::Run { foreground: true } => run_foreground(conn, config)?,
        QueueCommands::Run { foreground: false } => {
            let exe = std::env::current_exe().context("failed to locate the conductor binary")?;
            match start_runner(conn, config, &exe)?.describe() {
                (message, false) => println!("{message}"),
                (message, true) => bail!("{message}"),
            }
            if let Some(note) = crate::queue_host::paused_note(conn)? {
                println!("{note}");
            }
        }
        QueueCommands::Stop => println!("{}", stop_message(runner::request_stop(conn)?)),
        QueueCommands::Pause {
            reason,
            for_,
            let_merges_finish,
            in_flight,
            except,
        } => println!(
            "{}",
            crate::queue_host::pause(
                conn,
                &queue::Caller::from_cli(None, config),
                &queue::PauseRequest {
                    reason,
                    for_,
                    let_merges_finish,
                    in_flight,
                    except,
                },
            )?
        ),
        QueueCommands::Resume => println!(
            "{}",
            crate::queue_host::resume(conn, &queue::Caller::from_cli(None, config))?
        ),
        QueueCommands::Pool { command } => handle_pool(command, conn, config)?,
        QueueCommands::ServeOutside => serve_outside(conn, config)?,
        QueueCommands::Service { command } => super::queue_service::handle(command, conn)?,
    }
    Ok(())
}

fn handle_pool(command: PoolCommands, conn: &Connection, config: &Config) -> Result<()> {
    let text = match command {
        PoolCommands::List { json } => {
            if json {
                let overview = queue::pools::pool_overview_json(conn, &config.queue, Utc::now())?;
                serde_json::to_string_pretty(&overview)?
            } else {
                let overview = queue::pools::pool_overview(conn, &config.queue, Utc::now())?;
                crate::queue_host::render_overview(&overview)
            }
        }
        PoolCommands::Set {
            pool,
            capacity,
            for_,
        } => {
            let prober = ClaudeProber::from_config(config);
            crate::queue_host::set_pool(conn, config, &pool, capacity, for_.as_deref(), &prober)?
        }
        PoolCommands::Reset { pool } => crate::queue_host::reset_pool(conn, &pool)?,
        PoolCommands::Assign {
            workflow,
            pool,
            repo,
            runs,
            capacity,
            for_,
        } => {
            let request = AssignRequest {
                workflow,
                pool,
                repo,
                runs: Some(runs.into()),
                capacity,
                for_,
            };
            crate::queue_host::assign_pool(conn, config, &request)?.message
        }
        PoolCommands::Unassign {
            workflow,
            repo,
            runs,
        } => {
            let repo = repo.as_deref();
            crate::queue_host::unassign_pool(conn, config, &workflow, repo, Some(runs.into()))?
                .message
        }
        PoolCommands::Run {
            pool,
            max_wait,
            label,
            command,
        } => {
            let (max_wait, label) = (max_wait.as_deref(), label.as_deref());
            let code = crate::pool_run::run(conn, config, &pool, max_wait, label, &command)?;
            std::process::exit(code);
        }
    };
    println!("{text}");
    Ok(())
}

/// The text `queue clear` prints: a line per removed (or, in a dry run, removable) item and per
/// item kept because it is in flight, then what is left.
fn render_clear_report(report: &queue::ClearReport, repo: Option<&str>) -> String {
    let mut lines = Vec::new();
    for item in &report.removed {
        lines.push(if report.dry_run {
            format!("Would remove {} ({})", item.label(), item.shown_state())
        } else {
            format!("Removed {} from the queue", item.label())
        });
    }
    for item in &report.in_flight {
        lines.push(format!(
            "Kept {}: {}; cancel its run before removing it",
            item.label(),
            item.state
        ));
    }
    if report.dry_run {
        lines.push(if report.removed.is_empty() {
            "Nothing to remove.".to_string()
        } else {
            "Nothing removed; pass --yes to remove them.".to_string()
        });
    } else if report.in_flight.is_empty() {
        lines.push(match repo {
            Some(slug) => format!("Nothing of {slug}'s is left in the queue"),
            None => "The queue is empty".to_string(),
        });
    }
    lines.join("\n")
}

/// How often a new runner tries again while a dead one's lease lasts.
const DEAD_RUNNER_POLL: std::time::Duration = std::time::Duration::from_secs(2);

/// The build this process records as the runner's or the server's.
fn this_build() -> String {
    format!(
        "{} {}",
        conductor_core::build_info::VERSION,
        conductor_core::build_info::get().git_sha
    )
}

/// `queue serve-outside`: give waiting runs started outside the queue their places, in this
/// process, until none waits or a queue runner does it.
fn serve_outside(conn: &Connection, config: &Config) -> Result<()> {
    let db = conductor_core::db::connection_db_path(conn)
        .context("serving waiting runs needs a database file")?;
    // As in `run_foreground`.
    crate::background::launch::pin_run_exe();
    let (pid, build) = (std::process::id(), this_build());
    // The file it opened first, which it looks at before each poll (#4701).
    let mut file = DatabaseFile::of(conn);
    println!("Serving waiting runs started outside the queue (pid {pid}, conductor {build})");
    let mut look = || file_look::look_at(&mut file);
    let end = outside::serve(&db, config, &CliQueueLauncher, pid, &build, &mut look)?;
    println!(
        "{}",
        match end {
            ServeEnd::NobodyWaits => "No run started outside the queue waits any more.",
            ServeEnd::QueueRunner => "A queue runner is running, and serves them.",
            ServeEnd::AlreadyServed => "Another process already serves them.",
            ServeEnd::DatabaseGone(gone) => gone.end(Watcher::ServeOutside),
        }
    );
    Ok(())
}

/// `queue run --foreground`: the runner loop, in this process.
fn run_foreground(conn: &Connection, config: &Config) -> Result<()> {
    let _guard = conductor_core::process_registry::register_or_warn(
        conductor_core::process_registry::ProcessKind::QueueRunner,
    );
    // Runs start from the binary this runner started from, even after a reinstall.
    crate::background::launch::pin_run_exe();
    let pid = std::process::id();
    let build = this_build();
    // The file it opened first, which it looks at before each poll (#4701).
    let mut file = DatabaseFile::of(conn);
    println!("Queue runner starting (pid {pid}, conductor {build})");
    let mut look = || file_look::look_at(&mut file);
    let mut said = false;
    loop {
        match run_loop(
            conn,
            config,
            Arc::new(CliQueueLauncher),
            pid,
            &build,
            &mut look,
        )? {
            LoopEnd::Stopped => println!("Queue runner stopped."),
            LoopEnd::LostClaim => println!("Another queue runner took over; exiting."),
            // A runner that died (a crash, a reboot) keeps the claim until its lease ends.
            LoopEnd::AlreadyRunning { pid: Some(dead) }
                if !conductor_core::process_utils::pid_is_alive(dead) =>
            {
                if !said {
                    println!(
                        "The queue runner with pid {dead} died; waiting for its lease to end."
                    );
                    said = true;
                }
                std::thread::sleep(DEAD_RUNNER_POLL);
                // `run_loop` opens the path again: not while the database may be gone.
                loop {
                    match look() {
                        Look::Same => break,
                        Look::Missed(miss) => {
                            tracing::warn!("{}", miss.warning(Watcher::QueueRunner));
                            std::thread::sleep(DEAD_RUNNER_POLL);
                        }
                        Look::Gone(gone) => gone.end(Watcher::QueueRunner),
                    }
                }
                continue;
            }
            LoopEnd::DatabaseGone(gone) => gone.end(Watcher::QueueRunner),
            LoopEnd::AlreadyRunning { pid: Some(live) } => {
                println!("Queue runner already running (pid {live}); exiting.")
            }
            LoopEnd::AlreadyRunning { pid: None } => {
                println!("Queue runner already running; exiting.")
            }
        }
        return Ok(());
    }
}

/// What `conductor queue status` was asked to show.
#[derive(Debug, Clone, Default)]
pub(crate) struct StatusRequest {
    pub json: bool,
    pub all: bool,
    pub brief: bool,
    pub filter: queue::ResolvedFilter,
}

/// What `conductor queue status` prints for `request`, from the read `entries`, the runner and
/// the watch mode in force. Without `--repo`, `--base`, `--open` and `--brief` the JSON is the full
/// JSON, as before them (#4516). The text lists the current bases, and every base on record with
/// `--all` (#4782).
pub(crate) fn render_status(
    conn: &Connection,
    config: &Config,
    request: &StatusRequest,
    mut entries: Vec<StatusEntry>,
    runner: &RunnerStatus,
    mode: &queue::watch::WatchModeStatus,
    painter: Painter,
) -> Result<String> {
    let now = Utc::now();
    let view = queue::StatusView {
        filter: request.filter.clone(),
        brief: request.brief,
        count_hidden: false,
    };
    if request.json {
        let status = view.json_for_read(conn, config, entries, runner, mode, now)?;
        return Ok(format!("{}\n", serde_json::to_string_pretty(&status)?));
    }
    let gate_waiting = |run_id: &str| {
        conductor_core::workflow::find_waiting_gate(conn, run_id)
            .ok()
            .flatten()
            .is_some()
    };
    let mut out = status_header(runner, Some(mode.line()), now, &gate_waiting);
    if request.brief {
        let hidden = view.keep(&mut entries);
        out.push_str(&render_brief_text(&entries, hidden, painter, now));
    } else {
        // The table hides the finished items itself, so `--open` changes nothing here.
        request.filter.apply_place(&mut entries);
        let agent_may = queue::agent_may_of_entries(conn, config, &entries, now);
        out.push_str(&render_status_text_with(
            &entries,
            request.all,
            &agent_may,
            painter,
        ));
    }
    out.push('\n');
    // Without `--all`, only the current bases (#4782), and how many others are on record.
    let shown = queue::StatusView::suites_shown_text(request.all);
    let suites = request.filter.suite_rows(conn, shown)?;
    if !suites.rows.is_empty() || suites.left_out > 0 {
        out.push_str("\nDevice suites on base branches:\n");
        for row in &suites.rows {
            out.push_str(&queue::branch_suites::format_status(row));
        }
        match suites.left_out {
            0 => {}
            1 => out.push_str("1 base with nothing to do left out (--all shows them)\n"),
            n => out.push_str(&format!(
                "{n} bases with nothing to do left out (--all shows them)\n"
            )),
        }
    }
    Ok(out)
}

/// `queue status --brief`: one line per unfinished item of `entries` (place, ticket, state, the
/// current step and its time, and the reason or question), then how many finished items were
/// left out (`hidden`).
pub(crate) fn render_brief_text(
    entries: &[StatusEntry],
    hidden: usize,
    painter: Painter,
    now: DateTime<Utc>,
) -> String {
    let rows: Vec<StatusRow> = entries
        .iter()
        .filter(|e| !e.item.state.is_finished())
        .map(|e| StatusRow::of_entry(e, None, now))
        .collect();
    let mut lines = brief_lines(&rows, painter);
    match hidden {
        0 => {}
        1 => lines.push("1 finished item left out".to_string()),
        n => lines.push(format!("{n} finished items left out")),
    }
    lines.join("\n")
}

/// The line of each of the unfinished `rows` in the brief form, or one that says there is none.
fn brief_lines(rows: &[StatusRow], painter: Painter) -> Vec<String> {
    if rows.is_empty() {
        return vec![NO_UNFINISHED.to_string()];
    }
    rows.iter()
        .map(|row| {
            let brief = &row.brief;
            format!(
                "{:<4} {:<22} {} {:<24} {}",
                row.position,
                truncate_str(&brief.ticket, 22),
                // Padded before it is painted, so the codes don't count toward the width.
                painter.paint(&format!("{:<9}", brief.state), tone_style(row.tone)),
                brief.step_text(),
                brief.reason.as_deref().unwrap_or("-")
            )
            .trim_end()
            .to_string()
        })
        .collect()
}

/// A refused `--release` action exits with the code of its error, 27 for invalid input, adding
/// or removing nothing (#4454). Other errors pass through.
fn release_refusal(error: conductor_core::error::ConductorError) -> anyhow::Error {
    if matches!(
        error,
        conductor_core::error::ConductorError::InvalidInput(_)
    ) {
        eprintln!("Error: {error:#}");
        std::process::exit(error.exit_code());
    }
    error.into()
}

/// The runner's lines above the status table, as the tests read them (no run waits at a gate).
#[cfg(test)]
pub(crate) fn render_runner(r: &RunnerStatus, now: DateTime<Utc>) -> String {
    render_runner_with(r, now, &|_| false)
}

/// [`render_runner`], with whether the run of a queued release waits at a gate (#4454).
fn render_runner_with(
    r: &RunnerStatus,
    now: DateTime<Utc>,
    gate_waiting: &dyn Fn(&str) -> bool,
) -> String {
    let age = |t: &Option<String>| {
        t.as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|t| {
                let secs = (now - t.with_timezone(&Utc)).num_seconds().max(0);
                format!("{secs}s ago")
            })
            .unwrap_or_else(|| "never".to_string())
    };
    let mut out = match (r.running, r.pid) {
        (true, Some(pid)) => {
            let mut line = format!(
                "Queue runner: running (pid {pid}, heartbeat {}",
                age(&r.heartbeat_at)
            );
            if r.stop_requested_at.is_some() {
                line.push_str(", stopping");
            }
            line.push(')');
            line
        }
        // Only the runner moves an item after its run, so a shown state can be behind (#3951).
        _ => "Queue runner: not running (start it with `conductor queue run`); states shown may \
              lag behind their runs until it runs"
            .to_string(),
    };
    if let (Some(since), false) = (&r.queue_stopped_at, r.running) {
        out.push_str(&format!(
            "\nQueue stopped since {since}: nothing queued starts until `conductor queue run`"
        ));
    }
    if let Some(server) = &r.outside_runner {
        out.push_str(&format!(
            "\nRuns started outside the queue get their pool places from pid {} (heartbeat {}), \
             which starts nothing queued",
            server.pid,
            age(&Some(server.heartbeat_at.clone()))
        ));
    }
    if let Some(pause) = &r.pause {
        out.push_str(&format!(
            "\nQueue paused {}; runs in flight go on, {}; nothing new starts (`conductor queue \
             resume`)",
            crate::queue_host::describe_pause(pause),
            if pause.let_merges_finish {
                "approved items still merge"
            } else {
                "approved items wait too"
            }
        ));
        if let Some(version) = &pause.until_conductor {
            out.push_str(&format!("\n{}", install_pause_line(version)));
        }
    }
    for size in &r.pools_set_live {
        out.push_str(&format!(
            "\n{}",
            crate::queue_host::describe_live_size(size)
        ));
    }
    for process in &r.pool_processes {
        let stands = if process.has_place {
            "has a place"
        } else {
            "waits"
        };
        out.push_str(&format!(
            "\nPool {}: {stands}: {} since {} (`conductor queue pool run`)",
            process.pool, process.label, process.since
        ));
    }
    if let Some(until) = &r.admission_hold_until {
        // A refused merge's hold lives in the runner's memory, so status can't show it (#3875).
        out.push_str(&format!(
            "\n  ticket runs held until {until}: {}; merges are still checked unless a refused \
             merge holds them (`conductor queue run` checks again now)",
            r.admission_message
                .as_deref()
                .unwrap_or("usage admission refused")
        ));
    }
    if let Some(hold) = &r.disk_hold {
        out.push_str(&format!(
            "\n  nothing new starts: waiting for disk space since {}: {}; runs in flight go on, \
             and it starts again by itself once there is room",
            hold.since,
            hold.describe()
        ));
    }
    if let Some(e) = &r.last_error {
        out.push_str(&format!("\n  last error: {e}"));
    }
    for line in release_lines(&r.releases, gate_waiting) {
        out.push_str(&format!("\n{line}"));
    }
    out
}

/// What `queue status` says of the install pause of conductor `version` (#4454).
fn install_pause_line(version: &str) -> String {
    format!(
        "Paused until conductor {version} is installed: run scripts/release/finish.sh {version}, \
         then conductor queue run"
    )
}

/// The releases the queue waits for or targets (#3819), as the runner last found them: one line
/// each, then its open issues and those not queued. A queued release (#4454) says where it is
/// instead; `gate_waiting` says whether a run waits at a gate.
fn release_lines(
    releases: &[queue::release_wait::QueueRelease],
    gate_waiting: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    use queue::release_queue::{describe, QueuedReleaseState};
    let mut lines = Vec::new();
    for release in releases {
        let ready = if release.ready { "; ready to ship" } else { "" };
        let waiting = if release.waiting.is_empty() {
            String::new()
        } else {
            format!("; {} waiting for it", release.waiting.join(", "))
        };
        match &release.queued {
            Some(queued) => {
                let at_gate = match &queued.state {
                    QueuedReleaseState::Running { run_id } => gate_waiting(run_id),
                    _ => false,
                };
                lines.push(format!(
                    "Release {} {}: {}{waiting}",
                    release.repo,
                    release.version,
                    describe(release, queued, at_gate)
                ));
            }
            None => lines.push(format!(
                "Release {} {}: {}{ready}{waiting}",
                release.repo, release.version, release.state
            )),
        }
        if !release.open_issues.is_empty() {
            lines.push(format!("  open issues: {}", release.open_issues.join("; ")));
        }
        if !release.not_queued.is_empty() {
            lines.push(format!(
                "  open but not queued: {} (run `conductor queue add` again to queue them)",
                release.not_queued.join("; ")
            ));
        }
    }
    lines
}

pub(crate) fn render_add_report(report: &AddReport) -> String {
    let mut lines = Vec::new();
    for item in &report.added {
        lines.push(format!(
            "Queued {} (position {}, base {}, workflow {})",
            item.label(),
            item.position,
            item.base_branch,
            item.workflow
        ));
    }
    if let Some(placed) = &report.placed {
        lines.push(match &placed.anchor {
            Some(anchor) => format!("Placed {} {anchor}", placed.placement),
            None => format!("Placed {}", placed.placement),
        });
    }
    for s in &report.skipped {
        lines.push(format!("Skipped {}: {}", s.ticket, s.reason));
    }
    for s in &report.lookup_failed {
        lines.push(format!("Warning: {}: {}", s.ticket, s.reason));
    }
    for s in &report.held_by {
        lines.push(format!("{} waits: {}", s.ticket, s.reason));
    }
    if !report.held_by.is_empty() {
        lines.push(
            "`conductor queue approve <ticket>` starts a ticket without such a blocker."
                .to_string(),
        );
    }
    for s in &report.blocker_warnings {
        lines.push(format!("Warning: {}: {}", s.ticket, s.reason));
    }
    // Held before it starts (#4600): nobody has read it, or its author isn't trusted.
    for s in &report.will_be_held {
        lines.push(queue::start_hold::add_note(&s.ticket, &s.reason));
    }
    match report.checking.len() {
        0 => {}
        1 => lines.push(
            "The queue runner checks that the ticket is ready before it starts it (see `conductor \
             queue status`)."
                .to_string(),
        ),
        n => lines.push(format!(
            "The queue runner checks that each of the {n} tickets is ready before it starts it, \
             one check at a time (see `conductor queue status`)."
        )),
    }
    // Added `--after-release` (#3819): they wait for that release to ship.
    if let (Some(after), false) = (&report.after_release, report.added.is_empty()) {
        lines.push(format!(
            "They wait for release/{after} to ship: once its PR has merged and tag v{after} is \
             on the default branch, the runner creates {} from it and starts them (see \
             `conductor queue status`).",
            report.base_branch
        ));
    }
    if lines.is_empty() {
        lines.push("Nothing to queue.".to_string());
    }
    // A base the add chose itself (a milestone's release branch) comes first.
    if let Some(note) = &report.base_note {
        lines.insert(0, format!("base: {} ({note})", report.base_branch));
    }
    lines.join("\n")
}

/// The color of the STATE column for a row's tone.
fn tone_style(tone: RowTone) -> Style {
    match tone {
        RowTone::Attention => color::ATTENTION,
        RowTone::WaitingForPerson => color::WAITING_FOR_PERSON,
        RowTone::Active => color::ACTIVE,
        RowTone::Plain => color::DEFAULT,
        RowTone::Muted => color::MUTED,
    }
}

/// The line that says how many finished items the table leaves out.
fn hidden_line(hidden: usize) -> String {
    match hidden {
        1 => "1 finished item hidden (use --all to show it)".to_string(),
        n => format!("{n} finished items hidden (use --all to show them)"),
    }
}

const NO_UNFINISHED: &str = "No unfinished items in the queue.";

/// How many lines of a held ticket's questions `queue status` shows under its row.
const QUESTION_LINES: usize = 4;

/// The status table. Without `all`, finished items are left out and counted in the last line.
#[cfg(test)]
pub(crate) fn render_status_text(entries: &[StatusEntry], all: bool, painter: Painter) -> String {
    render_status_text_with(entries, all, &HashMap::new(), painter)
}

/// The text of `queue status`, with ` (a person's)` after what an item waits on when no agent may
/// answer it now, by `agent_may` (#4514).
pub(crate) fn render_status_text_with(
    entries: &[StatusEntry],
    all: bool,
    agent_may: &HashMap<String, queue::watch::AgentMay>,
    painter: Painter,
) -> String {
    if entries.is_empty() {
        return "Queue is empty.".to_string();
    }
    let shown: Vec<&StatusEntry> = entries
        .iter()
        .filter(|e| all || !e.item.state.is_finished())
        .collect();
    let hidden = entries.len() - shown.len();
    if shown.is_empty() {
        let count = hidden_line(hidden);
        return format!("{NO_UNFINISHED}\n{count}");
    }
    let now = Utc::now();
    let rows = shown.into_iter().map(|e| {
        let persons = agent_may.get(&e.item.id).is_some_and(|may| !may.allowed);
        (StatusRow::of_entry(e, None, now), persons)
    });
    let mut out = render_table(rows, painter);
    if hidden > 0 {
        out.push('\n');
        out.push_str(&hidden_line(hidden));
    }
    out
}

/// The table of `rows`, each with whether only a person may answer it now, and the lines under
/// its rows.
fn render_table(rows: impl Iterator<Item = (StatusRow, bool)>, painter: Painter) -> String {
    let mut out = format!(
        "{:<4} {:<22} {:<30} {:<9} {:<16} {:<10} {:<8} {}\n",
        "POS", "TICKET", "TITLE", "STATE", "BASE", "RUN", "PR", "WAITS ON"
    );
    for (row, persons) in rows {
        let item = &row.brief;
        let run = match &row.run {
            Some(run) => run.chars().take(8).collect::<String>(),
            None => "-".into(),
        };
        let pr = item.pr.map_or_else(|| "-".into(), |n| format!("#{n}"));
        // The same text as the item's `display.detail` in the JSON (#4264).
        let mut waits = row.waits_on.clone().unwrap_or_else(|| "-".into());
        if persons {
            waits.push_str(" (a person's)");
        }
        out.push_str(&format!(
            "{:<4} {:<22} {:<30} {} {:<16} {:<10} {:<8} {}\n",
            row.position,
            truncate_str(&item.ticket, 22),
            truncate_str(&row.title, 30),
            // Padded before it is painted, so the codes don't count toward the width.
            painter.paint(&format!("{:<9}", item.state), tone_style(row.tone)),
            truncate_str(&item.base_branch, 16),
            run,
            pr,
            waits
        ));
        for warning in &row.blocker_warnings {
            out.push_str(&format!("     Warning: {warning}\n"));
        }
        // A sign that an agent step of its runs is stuck (#4090): a warning, not a state.
        for sign in &row.stuck_signs {
            out.push_str(&format!("     Stuck: {}\n", truncate_str(sign, 110)));
        }
        // A ticket moved to another milestone while queued (#3819): flagged, not moved.
        if let Some(milestone) = &row.milestone_mismatch {
            out.push_str(&format!(
                "     Warning: the ticket is now in milestone {milestone}, but its item still \
                 targets {}; remove and add it again if the move was meant\n",
                item.base_branch
            ));
        }
        // Why an unfinished item is prepared again (#4351).
        if let Some(line) = &row.sent_back {
            out.push_str(&format!("     {}\n", truncate_str(line, 110)));
        }
        // A held ticket's questions, a few lines under its row.
        if let Some(questions) = &row.questions {
            let lines: Vec<&str> = queue::check::question_lines(questions).collect();
            for line in lines.iter().take(QUESTION_LINES) {
                out.push_str(&format!("     {}\n", truncate_str(line, 110)));
            }
            if lines.len() > QUESTION_LINES {
                out.push_str(&format!(
                    "     ... {} more lines (`conductor queue status --json` has them all)\n",
                    lines.len() - QUESTION_LINES
                ));
            }
        }
    }
    out.trim_end().to_string()
}

/// What `conductor queue status --server` prints as text for another server's queue: as
/// [`render_status`], without the device suites and the finished items, which aren't sent.
pub(crate) fn render_remote_status(text: RemoteQueueText, brief: bool, painter: Painter) -> String {
    let now = Utc::now();
    // Another server's runs aren't in this database.
    let mut out = status_header(
        &text.runner,
        text.watch_mode.as_ref().map(|mode| mode.line()),
        now,
        &|_| false,
    );
    let rows: Vec<StatusRow> = text.rows.into_iter().filter(|r| !r.finished).collect();
    out.push_str(&unfinished_rows_text(rows, brief, painter));
    out.push('\n');
    out
}

/// The runner line, then the watch mode line when there is a `mode`: the top of `queue status`
/// as text, whether the queue is this machine's or another server's.
fn status_header(
    runner: &RunnerStatus,
    mode: Option<String>,
    now: DateTime<Utc>,
    gate_waiting: &dyn Fn(&str) -> bool,
) -> String {
    let mut out = format!("{}\n", render_runner_with(runner, now, gate_waiting));
    if let Some(mode) = mode {
        out.push_str(&format!("Watch mode: {mode}\n"));
    }
    out
}

/// The unfinished `rows` as the brief lines or the table, or the line that says there is none.
fn unfinished_rows_text(rows: Vec<StatusRow>, brief: bool, painter: Painter) -> String {
    if brief {
        brief_lines(&rows, painter).join("\n")
    } else if rows.is_empty() {
        NO_UNFINISHED.to_string()
    } else {
        render_table(rows.into_iter().map(|row| (row, false)), painter)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{queued, NothingMerged};
    use conductor_core::queue::pools::{LivePoolSize, PoolProcess};
    use conductor_core::queue::CheckState;
    use conductor_core::queue::{
        BeingFixed, ItemSendBack, ParkedFrom, QueueItem, QueueState, QueueStatusAfter, RetryAction,
        RetryOption, RetryPlan, SignOff, WaitingForMerge, WaitingForSlot,
    };
    use conductor_core::test_helpers::{
        create_test_conn, insert_test_repo, t0, StubTicketFetch, T0,
    };
    use conductor_core::waits::{ResourceWait, Wait};
    use conductor_core::workflow::{WaitGateSummary, WorkflowRunStatus};

    /// `conductor queue add alpha <tickets>`.
    fn add_options(tickets: &[&str]) -> AddOptions {
        AddOptions {
            repo: "alpha".into(),
            tickets: tickets.iter().map(|t| t.to_string()).collect(),
            milestone: None,
            base: None,
            workflow: None,
            force: false,
            force_base: false,
            no_check: true,
            before: None,
            after: None,
            first: false,
            last: false,
            after_release: None,
        }
    }

    /// The live add, but with no merged PR and `fetch` for the ticket sync.
    fn live_io(fetch: &StubTicketFetch) -> AddIo<'_> {
        AddIo {
            fetch,
            ..AddIo::live(&NothingMerged)
        }
    }

    /// `conductor queue add` where origin knows only release 0.1.0 and has no release branch,
    /// and milestone 0.3.0 lists ticket 3 (#4742).
    fn add_on_origin(conn: &Connection, config: &Config, options: &AddOptions) -> String {
        use conductor_core::repo::Repo;
        use conductor_core::tickets::TicketInput;
        let fetch = StubTicketFetch::default();
        let list = |_: &Repo, title: &str| -> conductor_core::error::Result<Vec<TicketInput>> {
            assert_eq!(title, "0.3.0");
            Ok(vec![conductor_core::test_helpers::make_ticket(
                "3", "three",
            )])
        };
        let io = AddIo {
            lookup: &NothingMerged,
            list_milestone: &list,
            fetch: &fetch,
            branch_exists: &|_, _| Ok(false),
            release_known: &|_, v| Ok(v == "0.1.0"),
        };
        render_add_report(&add(conn, config, options, &io).unwrap())
    }

    #[test]
    fn queue_add_takes_a_release_whose_own_items_are_queued_for_after_release() {
        let (conn, config) = alpha();
        let syncer = conductor_core::tickets::TicketSyncer::new(&conn);
        let tickets = ["1", "2", "3"].map(|n| conductor_core::test_helpers::make_ticket(n, n));
        syncer.upsert_tickets("r1", &tickets).unwrap();
        let on = |n: &str, base: &str, after: &str| AddOptions {
            base: Some(base.into()),
            after_release: Some(after.into()),
            ..add_options(&[n])
        };
        add_on_origin(&conn, &config, &on("1", "release/0.2.0", "0.1.0"));

        // Named tickets: 0.2.0 isn't on origin, but alpha#1 goes into it.
        let waits = "They wait for release/0.2.0 to ship: once its PR has merged and tag v0.2.0 \
                     is on the default branch, the runner creates release/0.3.0 from it";
        let shown = add_on_origin(&conn, &config, &on("2", "release/0.3.0", "0.2.0"));
        assert!(shown.contains("Queued alpha#2"), "{shown}");
        assert!(shown.contains(waits), "{shown}");
        // A milestone.
        let milestone = AddOptions {
            milestone: Some("0.3.0".into()),
            after_release: Some("0.2.0".into()),
            ..add_options(&[])
        };
        let shown = add_on_origin(&conn, &config, &milestone);
        assert!(shown.contains("Queued alpha#3"), "{shown}");
        assert!(shown.contains("cut when release/0.2.0 ships"), "{shown}");
        assert!(shown.contains(waits), "{shown}");
        assert_eq!(queued(&conn), ["alpha#1", "alpha#2", "alpha#3"]);
    }

    /// A database with repo alpha, whose remote is `test/repo`.
    fn alpha() -> (Connection, Config) {
        let conn = create_test_conn();
        insert_test_repo(&conn, "r1", "alpha", "/tmp/cli-queue-alpha");
        (conn, Config::default())
    }

    #[test]
    fn queue_add_syncs_an_unknown_ticket_and_queues_it() {
        let (conn, config) = alpha();
        let fetch = StubTicketFetch::default().with_tickets("test/repo", &["7"]);
        let report = add(&conn, &config, &add_options(&["7"]), &live_io(&fetch)).unwrap();
        assert_eq!(report.added.len(), 1, "{report:?}");
        assert_eq!(fetch.fetches(), 1);
        assert_eq!(queued(&conn), ["alpha#7"]);
    }

    #[test]
    fn queue_add_syncs_a_repo_once_for_two_unknown_tickets() {
        let (conn, config) = alpha();
        let fetch = StubTicketFetch::default().with_tickets("test/repo", &["7", "8"]);
        let options = add_options(&["7", "8"]);
        let report = add(&conn, &config, &options, &live_io(&fetch)).unwrap();
        assert_eq!(report.added.len(), 2, "{report:?}");
        assert_eq!(fetch.fetches(), 1);
        assert_eq!(queued(&conn), ["alpha#7", "alpha#8"]);
    }

    #[test]
    fn queue_add_of_a_known_ticket_syncs_nothing() {
        let (conn, config) = alpha();
        let syncer = conductor_core::tickets::TicketSyncer::new(&conn);
        let known = conductor_core::test_helpers::make_ticket("1", "known");
        syncer.upsert_tickets("r1", &[known]).unwrap();
        let fetch = StubTicketFetch::default().with_tickets("test/repo", &["1"]);
        let report = add(&conn, &config, &add_options(&["1"]), &live_io(&fetch)).unwrap();
        assert_eq!(report.added.len(), 1, "{report:?}");
        assert_eq!(fetch.fetches(), 0);
    }

    #[test]
    fn queue_add_of_a_ticket_that_does_not_exist_says_the_repo_was_synced() {
        let (conn, config) = alpha();
        let fetch = StubTicketFetch::default().with_tickets("test/repo", &["7"]);
        let err = add(&conn, &config, &add_options(&["99"]), &live_io(&fetch)).unwrap_err();
        assert_eq!(
            err.to_string(),
            queue::not_found_after_sync("alpha", "99", None).to_string()
        );
        assert!(err.to_string().contains("synced just now"), "{err}");
        assert_eq!(fetch.fetches(), 1);
        assert!(queued(&conn).is_empty());
    }

    #[test]
    fn clear_removes_only_with_yes() {
        let conn = create_test_conn();
        let config = Config::default();
        insert_test_repo(&conn, "r1", "alpha", "/tmp/cli-queue-alpha");
        queue::insert_item(&conn, "r1", "1");
        let clear = |yes, json| {
            let command = QueueCommands::Clear {
                repo: Some("alpha".into()),
                yes,
                json,
            };
            handle_queue(command, &conn, &config).unwrap();
            queue::list_items(&conn).unwrap().len()
        };

        assert_eq!(clear(false, false), 1);
        assert_eq!(clear(false, true), 1);
        assert_eq!(clear(true, false), 0);
    }

    fn report(
        dry_run: bool,
        removed: Vec<QueueItem>,
        in_flight: Vec<QueueItem>,
    ) -> queue::ClearReport {
        queue::ClearReport {
            dry_run,
            removed,
            in_flight,
        }
    }

    #[test]
    fn clear_report_text_for_a_dry_run() {
        let pending = entry(QueueState::Pending, None).item;
        let running = entry(QueueState::Running, None).item;
        assert_eq!(
            render_clear_report(&report(true, vec![pending], vec![running]), None),
            "Would remove alpha#7 (pending)\n\
             Kept alpha#7: running; cancel its run before removing it\n\
             Nothing removed; pass --yes to remove them."
        );
        assert_eq!(
            render_clear_report(&report(true, vec![], vec![]), None),
            "Nothing to remove."
        );
    }

    #[test]
    fn clear_report_text_for_a_clear() {
        let pending = entry(QueueState::Pending, None).item;
        let running = entry(QueueState::Running, None).item;
        assert_eq!(
            render_clear_report(&report(false, vec![pending.clone()], vec![running]), None),
            "Removed alpha#7 from the queue\n\
             Kept alpha#7: running; cancel its run before removing it"
        );
        assert_eq!(
            render_clear_report(&report(false, vec![pending], vec![]), None),
            "Removed alpha#7 from the queue\nThe queue is empty"
        );
        assert_eq!(
            render_clear_report(&report(false, vec![], vec![]), Some("alpha")),
            "Nothing of alpha's is left in the queue"
        );
    }

    #[test]
    fn runner_lines_show_pid_heartbeat_hold_and_error() {
        let now = t0();
        let idle = RunnerStatus::default();
        assert!(render_runner(&idle, now).starts_with("Queue runner: not running"));
        // Only the runner moves items, so states may be behind their runs (#3951).
        assert!(
            render_runner(&idle, now).contains("states shown may lag behind their runs"),
            "{}",
            render_runner(&idle, now)
        );

        let live = RunnerStatus {
            running: true,
            pid: Some(77),
            heartbeat_at: Some((now - chrono::Duration::seconds(12)).to_rfc3339()),
            stop_requested_at: Some(now.to_rfc3339()),
            admission_hold_until: Some("2099-01-01T00:00:00+00:00".into()),
            admission_message: Some("over the 5-hour threshold".into()),
            last_error: Some("boom".into()),
            ..Default::default()
        };
        let text = render_runner(&live, now);
        assert!(
            text.contains("running (pid 77, heartbeat 12s ago, stopping)"),
            "{text}"
        );
        assert!(
            text.contains(
                "ticket runs held until 2099-01-01T00:00:00+00:00: over the 5-hour threshold; \
                 merges are still checked"
            ),
            "{text}"
        );
        assert!(
            text.contains("`conductor queue run` checks again now"),
            "{text}"
        );
        assert!(text.contains("last error: boom"));
    }

    /// A queued release's `Release` line in each of its states (#4454).
    #[test]
    fn a_queued_release_says_where_it_is_on_its_release_line() {
        use queue::release_queue::{QueuedRelease, QueuedReleaseState};
        use queue::release_wait::QueueRelease;
        let release = |state: QueuedReleaseState| QueueRelease {
            repo: "conductor-ai".into(),
            version: "0.55.0".into(),
            state: "no release PR from release/0.55.0 into main yet".into(),
            open_issues: vec!["#41 One".into(), "#42 Two".into()],
            queued: Some(QueuedRelease {
                id: "01MB9F0Z5T3V8Q2X7C4N6K1RJD".into(),
                added_at: "2027-01-02T09:00:00Z".into(),
                state,
            }),
            ..QueueRelease::default()
        };
        let line = |state: QueuedReleaseState, at_gate: bool| {
            release_lines(&[release(state)], &|_| at_gate)[0].clone()
        };
        assert_eq!(
            line(QueuedReleaseState::Waiting, false),
            "Release conductor-ai 0.55.0: queued, starts when #41 and #42 are closed"
        );
        let running = || QueuedReleaseState::Running {
            run_id: "01MB9G".into(),
        };
        assert_eq!(
            line(running(), true),
            "Release conductor-ai 0.55.0: running (run 01MB9G), waits at its gate for a person"
        );
        assert_eq!(
            line(running(), false),
            "Release conductor-ai 0.55.0: running (run 01MB9G)"
        );
        assert_eq!(
            line(
                QueuedReleaseState::Failed {
                    run_id: Some("01MB9G".into()),
                    reason: "rejected at the gate: the notes miss #41".into(),
                },
                false
            ),
            "Release conductor-ai 0.55.0: failed, rejected at the gate: the notes miss #41 \
             (run 01MB9G)"
        );
        // A release that isn't queued keeps today's line.
        let plain = QueueRelease {
            queued: None,
            ..release(QueuedReleaseState::Waiting)
        };
        assert_eq!(
            release_lines(&[plain], &|_| false)[0],
            "Release conductor-ai 0.55.0: no release PR from release/0.55.0 into main yet"
        );
    }

    #[test]
    fn the_install_pause_says_what_ends_it() {
        let now = t0();
        let paused = RunnerStatus {
            pause: Some(queue::QueuePause {
                reason: Some("installing conductor 0.55.0".into()),
                since: "2027-01-02T10:00:00+00:00".into(),
                until: None,
                until_conductor: Some("0.55.0".into()),
                let_merges_finish: true,
                except: Vec::new(),
                paused_runs: Vec::new(),
            }),
            ..Default::default()
        };
        let text = render_runner(&paused, now);
        assert!(
            text.contains(
                "Paused until conductor 0.55.0 is installed: run scripts/release/finish.sh \
                 0.55.0, then conductor queue run"
            ),
            "{text}"
        );
        assert!(text.contains("approved items still merge"), "{text}");
    }

    #[test]
    fn runner_lines_show_the_disk_space_hold_with_its_path_and_free_space() {
        let now = t0();
        let held = RunnerStatus {
            running: true,
            pid: Some(77),
            heartbeat_at: Some(now.to_rfc3339()),
            disk_hold: Some(queue::DiskHold {
                path: "/tmp".into(),
                free_gb: 12.3,
                free_bytes: 13_207_024_435,
                min_free_gb: 20,
                since: "2026-12-25T10:00:00+00:00".into(),
            }),
            ..Default::default()
        };
        let text = render_runner(&held, now);
        assert!(
            text.contains(
                "\n  nothing new starts: waiting for disk space since 2026-12-25T10:00:00+00:00: \
                 /tmp has 12.3 GB free, below [queue] min_free_disk_gb = 20; runs in flight go \
                 on"
            ),
            "{text}"
        );
        assert!(!render_runner(&RunnerStatus::default(), now).contains("disk space"));
    }

    #[test]
    fn runner_lines_show_the_queue_pause() {
        let now = t0();
        let mut paused = RunnerStatus {
            running: true,
            pid: Some(77),
            heartbeat_at: Some(now.to_rfc3339()),
            pause: Some(queue::QueuePause {
                reason: Some("cutting 0.34.2".into()),
                since: "2026-12-17T10:00:00+00:00".into(),
                until: Some("2026-12-17T12:00:00+00:00".into()),
                until_conductor: None,
                let_merges_finish: true,
                except: Vec::new(),
                paused_runs: Vec::new(),
            }),
            ..Default::default()
        };
        let text = render_runner(&paused, now);
        assert!(
            text.contains(
                "Queue paused since 2026-12-17T10:00:00+00:00 until 2026-12-17T12:00:00+00:00: \
                 cutting 0.34.2; runs in flight go on, approved items still merge; nothing new \
                 starts (`conductor queue resume`)"
            ),
            "{text}"
        );
        paused.pause.as_mut().unwrap().let_merges_finish = false;
        assert!(render_runner(&paused, now).contains("approved items wait too"));
        assert!(!render_runner(&RunnerStatus::default(), now).contains("Queue paused"));
    }

    #[test]
    fn runner_lines_show_the_sizes_set_live() {
        let size = |pool: &str, capacity, default_capacity, until: Option<&str>| LivePoolSize {
            pool: pool.into(),
            capacity,
            default_capacity,
            until: until.map(str::to_string),
        };
        let status = RunnerStatus {
            pools_set_live: vec![
                size("agent", 2, Some(1), Some("2026-12-17T12:00:00+00:00")),
                size("merge:*", 0, None, None),
            ],
            ..Default::default()
        };
        let text = render_runner(&status, t0());
        assert!(
            text.ends_with(
                "\nPool agent: 2 places, set live until 2026-12-17T12:00:00+00:00; config: 1 (\
                 `conductor queue pool reset agent`)\n\
                 Pool merge:*: 0 places, set live (`conductor queue pool reset 'merge:*'`)"
            ),
            "{text}"
        );
        assert!(!render_runner(&RunnerStatus::default(), t0()).contains("Pool "));
    }

    #[test]
    fn runner_lines_show_the_commands_with_a_pool_place() {
        let process = |label: &str, has_place| PoolProcess {
            pool: "simulator".into(),
            label: label.into(),
            has_place,
            since: "2026-12-17T12:00:00+00:00".into(),
        };
        let status = RunnerStatus {
            pool_processes: vec![
                process("ui-test.sh (alpha#41, ticket-to-pr at implement)", true),
                process("ui-test.sh (pid 4242)", false),
            ],
            ..Default::default()
        };
        let text = render_runner(&status, t0());
        assert!(
            text.ends_with(
                "\nPool simulator: has a place: ui-test.sh (alpha#41, ticket-to-pr at implement) \
                 since 2026-12-17T12:00:00+00:00 (`conductor queue pool run`)\n\
                 Pool simulator: waits: ui-test.sh (pid 4242) since 2026-12-17T12:00:00+00:00 \
                 (`conductor queue pool run`)"
            ),
            "{text}"
        );
    }

    #[test]
    fn status_names_a_stopped_queue_and_who_serves_the_other_runs() {
        let now = t0();
        let mut status = RunnerStatus {
            queue_stopped_at: Some("2026-12-17T12:00:00+00:00".into()),
            outside_runner: Some(conductor_core::queue::outside::OutsideRunner {
                pid: 77,
                build: "test".into(),
                started_at: now.to_rfc3339(),
                heartbeat_at: now.to_rfc3339(),
            }),
            ..Default::default()
        };
        let text = render_runner(&status, now);
        assert!(
            text.contains("\nQueue stopped since 2026-12-17T12:00:00+00:00: nothing queued starts"),
            "{text}"
        );
        assert!(text.contains("from pid 77 (heartbeat 0s ago)"), "{text}");

        // A runner that still has to exit is shown as stopping.
        status.running = true;
        status.pid = Some(1);
        assert!(!render_runner(&status, now).contains("Queue stopped"));
        assert_eq!(
            render_runner(&RunnerStatus::default(), now).lines().count(),
            1
        );
    }

    #[test]
    fn status_text_names_the_queue_pause_in_waits_on() {
        let mut held = entry(QueueState::Ready, None);
        held.item.parked_reason = None;
        held.wait = Some(Wait::Resource(ResourceWait::QueuePaused {
            reason: None,
            until: None,
        }));
        let text = plain_text(&[held]);
        assert!(
            text.contains("the queue pause (`conductor queue resume`)"),
            "{text}"
        );
    }

    /// A ticket found ready but edited during its check (#4220) shows as settling, with the time
    /// of its re-check and no questions, and needs no person.
    #[test]
    fn status_text_shows_a_settling_item_and_when_it_is_checked_again() {
        let mut e = entry(QueueState::Parked, None);
        e.item.parked_from = Some(ParkedFrom::Run);
        e.item.parked_reason = Some("changed while it was being checked".into());
        let until = "2099-01-01T12:34:00+00:00";
        e.item.check = Some(queue::ItemCheck {
            state: CheckState::Held,
            note: None,
            run_id: None,
            fingerprint: None,
            verdict: None,
            questions: Some("1. Which API?".into()),
            checked_at: None,
            settling_until: Some(until.into()),
        });
        let e = settle(e);
        assert!(e.person_request.is_none());
        assert!(!e.needs_person());
        let local = e
            .item
            .check
            .as_ref()
            .unwrap()
            .settling_until_local()
            .unwrap();
        let text = plain_text(std::slice::from_ref(&e));
        let row = text.lines().nth(1).unwrap();
        assert!(row.contains(" settling "), "{text}");
        assert!(
            row.ends_with(&format!(
                "changed during its check: checked again at {local}"
            )),
            "{text}"
        );
        assert!(!text.contains("Which API?"), "{text}");
    }

    #[test]
    fn status_text_gives_the_reason_a_start_is_held() {
        let waits_on = |change: fn(&mut QueueItem)| {
            let mut held = entry(QueueState::Ready, None);
            held.item.parked_reason = None;
            held.wait = Some(Wait::Resource(ResourceWait::StartHeld {
                reason: "alpha#3 is merging".into(),
            }));
            change(&mut held.item);
            let text = plain_text(&[held]);
            let row = text.lines().nth(1).unwrap();
            // The item has PR #9, the column before.
            row.split_once(" #9 ").unwrap().1.trim().to_string()
        };
        assert_eq!(waits_on(|_| {}), "alpha#3 is merging");
        assert_eq!(
            waits_on(|i| i.resume_from_step = Some("verify".into())),
            "alpha#3 is merging, then resume from step verify"
        );
        let due = waits_on(|i| {
            i.state = QueueState::Pending;
            i.check = Some(queue::ItemCheck {
                state: CheckState::Due,
                note: None,
                run_id: None,
                fingerprint: None,
                verdict: None,
                questions: None,
                checked_at: None,
                settling_until: None,
            });
        });
        assert_eq!(
            due,
            "its check that the ticket is ready: alpha#3 is merging"
        );
    }

    /// The kind, actor, note and detail of each row of `queue_actions` (#4700).
    fn pause_rows(conn: &Connection) -> Vec<(String, String, Option<String>, Option<String>)> {
        let to = t0() + chrono::Duration::days(1);
        queue::actions_between(conn, t0() - chrono::Duration::days(1), to, None)
            .unwrap()
            .into_iter()
            .map(|r| (r.kind.name(), r.actor.name(), r.note, r.detail))
            .collect()
    }

    /// A pause and a resume from the CLI each add one row with the actor and the reason (#4700);
    /// a refused pause and a resume of a queue that isn't paused add none.
    #[test]
    fn a_pause_and_a_resume_from_the_cli_each_add_one_row() {
        let conn = create_test_conn();
        let config = Config::default();
        // As `conductor queue pause` in a person's shell, and in an agent's.
        for (env, actor) in [(None, "person"), (Some("1"), "agent")] {
            let caller = queue::Caller::from_cli_env(None, env, &config);
            let before = pause_rows(&conn).len();
            crate::queue_host::pause_at(
                &conn,
                &caller,
                &queue::PauseRequest {
                    reason: Some("0.52.0 starts after 0.51.0 is installed".into()),
                    for_: Some("2h".into()),
                    ..Default::default()
                },
                t0(),
            )
            .unwrap();
            let until = (t0() + chrono::Duration::hours(2)).to_rfc3339();
            assert_eq!(
                pause_rows(&conn)[before..],
                [(
                    "pause".to_string(),
                    actor.to_string(),
                    Some("0.52.0 starts after 0.51.0 is installed".to_string()),
                    Some(serde_json::json!({ "until": until }).to_string()),
                )]
            );

            crate::queue_host::resume_at(&conn, &caller, t0()).unwrap();
            let resumed = ("resume".to_string(), actor.to_string(), None, None);
            assert_eq!(pause_rows(&conn)[before + 1..], [resumed]);
            // Nothing to resume: no action, no row.
            crate::queue_host::resume_at(&conn, &caller, t0()).unwrap();
            assert_eq!(pause_rows(&conn).len(), before + 2);
        }

        let refused = crate::queue_host::pause_at(
            &conn,
            &queue::Caller::person(),
            &queue::PauseRequest {
                for_: Some("soon".into()),
                ..Default::default()
            },
            t0(),
        );
        assert!(refused.is_err());
        assert_eq!(pause_rows(&conn).len(), 4, "a refused pause adds no row");
    }

    #[test]
    fn pause_and_resume_store_and_clear_the_pause() {
        let conn = create_test_conn();
        let message = crate::queue_host::pause_at(
            &conn,
            &queue::Caller::person(),
            &queue::PauseRequest {
                reason: Some("release".into()),
                for_: None,
                let_merges_finish: true,
                ..Default::default()
            },
            t0(),
        )
        .unwrap();
        assert!(message.starts_with("Queue paused since "), "{message}");
        assert!(message.contains(": release."), "{message}");
        assert!(message.contains("approved items still merge"), "{message}");
        assert!(message.contains("No queue runner is running"), "{message}");
        assert!(crate::queue_host::paused_note_at(&conn, t0())
            .unwrap()
            .is_some());

        let message = crate::queue_host::resume_at(&conn, &queue::Caller::person(), t0()).unwrap();
        assert!(message.starts_with("Queue resumed"), "{message}");
        assert!(queue::read_pause_at(&conn, t0()).unwrap().is_none());
        assert_eq!(
            crate::queue_host::resume_at(&conn, &queue::Caller::person(), t0()).unwrap(),
            "The queue wasn't paused."
        );
        assert!(crate::queue_host::paused_note_at(&conn, t0())
            .unwrap()
            .is_none());

        let refused = crate::queue_host::pause_at(
            &conn,
            &queue::Caller::person(),
            &queue::PauseRequest {
                for_: Some("soon".into()),
                ..Default::default()
            },
            t0(),
        );
        assert!(refused.is_err());
    }

    /// A `--for` over 30 days is refused and stores nothing; exactly 30 days is taken, and the
    /// pause ends exactly 30 days after the pause was set.
    #[test]
    fn a_pause_over_thirty_days_is_refused() {
        let conn = create_test_conn();
        let pause_for = |length: &str| {
            crate::queue_host::pause_at(
                &conn,
                &queue::Caller::person(),
                &queue::PauseRequest {
                    for_: Some(length.into()),
                    ..Default::default()
                },
                t0(),
            )
        };

        let refused = pause_for("31d").unwrap_err().to_string();
        assert!(refused.contains("at most 30 days"), "{refused}");
        assert!(queue::read_pause_at(&conn, t0()).unwrap().is_none());

        pause_for("30d").unwrap();
        let pause = queue::read_pause_at(&conn, t0()).unwrap().unwrap();
        let until = pause.until.expect("a --for pause has an end");
        assert_eq!(
            conductor_core::test_helpers::at(&until),
            t0() + chrono::Duration::days(30)
        );
    }

    /// Work out the entry's `person_request` from its item and gate, as `snapshot` does. Call it
    /// again after changing the item.
    fn settle(mut entry: StatusEntry) -> StatusEntry {
        entry.person_request = queue::person_request(
            &entry.item,
            entry.waiting_gate.as_ref(),
            None,
            entry.retry.as_ref(),
            t0(),
        );
        entry
    }

    fn entry(state: QueueState, sign_off: Option<SignOff>) -> StatusEntry {
        settle(StatusEntry {
            item: QueueItem {
                id: "i".into(),
                repo_id: "r".into(),
                repo_slug: "alpha".into(),
                ticket_id: "t".into(),
                ticket_source_id: "7".into(),
                ticket_title: "seven".into(),
                ticket_url: String::new(),
                base_branch: "main".into(),
                workflow: "ticket-to-pr".into(),
                position: 0,
                state,
                workflow_run_id: Some("TICKETRUN1".into()),
                worktree_id: None,
                pr_number: Some(9),
                parked_reason: Some("needs sign-off".into()),
                created_at: String::new(),
                updated_at: String::new(),
                merge_run_id: Some("MERGERUN2".into()),
                prepare_run_id: None,
                sign_off,
                parked_from: None,
                parked_on: None,
                resume_from_step: None,
                already_fixed: None,
                after: None,
                being_fixed: None,
                check: None,
                hold: None,
                hold_ended: None,
                transient_retry_at: None,
                fix_from_note: None,
                base_conflict: None,
                send_backs: Vec::new(),
                done_blockers: Vec::new(),
                handed_off: None,
                after_release: None,
                milestone_mismatch: None,
                finished_run: None,
                start_holds: Vec::new(),
            },
            waiting_on: vec![],
            blocker_warnings: vec![],
            waiting_gate: None,
            waiting_for_merge: None,
            waiting_for_slot: None,
            retry: None,
            waiting_after: None,
            person_request: None,
            wait: None,
            run_status: None,
            delayed_step: None,
            running_step: None,
            waiting_external: None,
            stuck_signs: Vec::new(),
            cost_usd: None,
            waiting_for_release: None,
            needs_conductor: None,
        })
    }

    /// A failed item marked as being fixed until well after now (#3877). `settle` works its
    /// request out at `t0()`, but `needs_person` and the rendering read the clock themselves, so
    /// the mark runs until long after any real clock.
    fn being_fixed() -> StatusEntry {
        let mut fixing = entry(QueueState::Parked, None);
        fixing.item.parked_from = Some(ParkedFrom::Run);
        fixing.item.being_fixed = Some(BeingFixed {
            note: "fixing the flaky test on the PR".into(),
            since: T0.into(),
            until: "2099-01-01T00:00:00+00:00".into(),
        });
        settle(fixing)
    }

    /// A pending item that waits for alpha#3 to merge, then resumes (#3877).
    fn waiting_after() -> StatusEntry {
        let mut waiting = entry(QueueState::Pending, None);
        waiting.item.parked_reason = None;
        waiting.waiting_after = Some(QueueStatusAfter {
            item_id: "other".into(),
            repo: "alpha".into(),
            ticket: "3".into(),
            state: Some(QueueState::Running),
            action: RetryAction::Resume,
            from_step: Some("verify".into()),
            hold: false,
        });
        waiting
    }

    #[test]
    fn status_text_shows_a_wait_after_another_item_and_a_being_fixed_mark() {
        let text = plain_text(&[waiting_after(), being_fixed()]);
        assert!(
            text.contains("waiting on alpha#3 to merge, then resume from step verify"),
            "{text}"
        );
        assert!(
            text.contains("being fixed: fixing the flaky test on the PR (until "),
            "{text}"
        );
        // Neither needs a person, and `state` keeps its stored value.
        assert!(!waiting_after().needs_person());
        assert!(!being_fixed().needs_person());
        let json = conductor_core::queue::status_json(
            &[waiting_after(), being_fixed()],
            &RunnerStatus::default(),
        );
        let (after, fixing) = (&json["items"][0], &json["items"][1]);
        assert_eq!(after["state"], "pending");
        assert_eq!(after["needs_person"], false);
        assert_eq!(
            after["waiting_after"],
            serde_json::json!({
                "item_id": "other",
                "repo": "alpha",
                "ticket": "3",
                "state": "running",
                "action": "resume",
                "from_step": "verify",
                "hold": false,
            })
        );
        assert!(after["being_fixed"].is_null());
        assert_eq!(fixing["state"], "parked");
        assert_eq!(fixing["needs_person"], false);
        assert_eq!(
            fixing["being_fixed"]["note"],
            "fixing the flaky test on the PR"
        );
        assert!(fixing["waiting_after"].is_null());

        // An expired mark is a failure again.
        let mut expired = being_fixed();
        expired.item.being_fixed.as_mut().unwrap().until =
            (t0() - chrono::Duration::minutes(1)).to_rfc3339();
        let expired = settle(expired);
        assert!(expired.needs_person());
        let text = plain_text(&[expired]);
        assert!(
            text.contains("failed") && !text.contains("being fixed"),
            "{text}"
        );
    }

    #[test]
    fn status_text_shows_a_held_merge_with_nothing_after_it() {
        let mut held = waiting_after();
        held.item.state = QueueState::Approved;
        let after = held.waiting_after.as_mut().unwrap();
        after.action = RetryAction::MergeAgain;
        after.from_step = None;
        after.hold = true;
        let text = plain_text(&[held]);
        assert!(text.contains("merge held until alpha#3 merges"), "{text}");
        assert!(!text.contains(", then"), "{text}");
    }

    /// The default rendering, without color.
    fn plain_text(entries: &[StatusEntry]) -> String {
        render_status_text(entries, false, Painter::new(false))
    }

    /// A `running` item whose run completed while the runner was stopped (#3951).
    fn run_ended() -> StatusEntry {
        let mut e = entry(QueueState::Running, None);
        e.run_status = Some(WorkflowRunStatus::Completed);
        e
    }

    #[test]
    fn status_text_shows_a_run_the_runner_has_not_recorded() {
        let ended = run_ended();
        let text = plain_text(std::slice::from_ref(&ended));
        assert!(text.contains(" running   main"), "{text}");
        assert!(
            text.ends_with("run completed; the runner will update it"),
            "{text}"
        );
        let json = conductor_core::queue::status_json(&[ended], &RunnerStatus::default());
        assert_eq!(json["items"][0]["state"], "running");
        assert_eq!(json["items"][0]["run_status"], "completed");

        // A live run shows nothing extra.
        let mut live = entry(QueueState::Running, None);
        live.run_status = Some(WorkflowRunStatus::Running);
        assert!(!plain_text(&[live]).contains("the runner will update it"));
    }

    #[test]
    fn status_text_shows_a_slow_and_a_stalled_step() {
        use conductor_core::workflow::step_delay::{ChangeKind, LastChange};
        use conductor_core::workflow::{DelayLevel, LimitSource, StepDelay, StepLimit};

        let mut e = entry(QueueState::Running, None);
        let mut delay = StepDelay {
            level: DelayLevel::Slow,
            run_id: "TICKETRUN1".into(),
            workflow: "ticket-to-pr".into(),
            step_id: "s".into(),
            step_name: "implement".into(),
            started_at: "2026-12-16T11:00:00Z".into(),
            elapsed_ms: 41 * 60_000,
            limit: StepLimit {
                limit_ms: 2_184_000,
                source: LimitSource::Repo,
                p95_ms: Some(1_092_000),
                samples: 46,
                repo: Some(("alpha".into(), 46)),
                min_samples: 20,
                margin: 2.0,
                floored: false,
            },
            last_change: Some(LastChange {
                kind: ChangeKind::Agent,
                at: t0(),
                age_ms: 14 * 60_000,
            }),
        };
        const WHY: &str = "implement 41 min, limit 36.4 min (p95 18.2 × 2 from 46 alpha runs)";
        e.delayed_step = Some(delay.clone());
        let text = plain_text(std::slice::from_ref(&e));
        assert!(text.ends_with(&format!("slow: {WHY}")), "{text}");
        assert!(text.contains(" running   main"), "the state stays: {text}");

        delay.level = DelayLevel::Stalled;
        e.delayed_step = Some(delay);
        let text = plain_text(&[e]);
        assert!(
            text.ends_with(&format!("stalled: {WHY}, no change for 14 min")),
            "{text}"
        );
    }

    #[test]
    fn status_text_shows_a_stuck_sign_under_the_item() {
        let mut e = entry(QueueState::Running, None);
        e.stuck_signs = vec![conductor_core::workflow::stuck_signs::StuckSignSeen {
            sign: conductor_core::workflow::stuck_signs::StuckSign::NoChange,
            run_id: "TICKETRUN1".into(),
            step_name: "implement".into(),
            iteration: 0,
            step_id: "s".into(),
            agent_run_id: None,
            detail: "no change to the worktree in 20 turns (turns 1\u{2013}20)".into(),
            turn: 20,
            seen_at: "2026-12-16T11:20:00Z".into(),
        }];
        let text = plain_text(std::slice::from_ref(&e));
        assert!(
            text.ends_with(
                "\n     Stuck: implement: no change to the worktree in 20 turns (turns 1\u{2013}20)"
            ),
            "{text}"
        );
        assert!(text.contains(" running   main"), "the state stays: {text}");
        e.stuck_signs.clear();
        assert!(!plain_text(&[e]).contains("Stuck:"));
    }

    fn merging_at_a_gate() -> StatusEntry {
        at_a_gate(QueueState::Merging)
    }

    /// An item of `state` whose run waits at an open `human_review` gate.
    fn at_a_gate(state: QueueState) -> StatusEntry {
        let mut waiting = entry(state, None);
        waiting.waiting_gate = Some(WaitGateSummary {
            run_id: "GATERUN3".into(),
            workflow_name: "verify-and-merge".into(),
            step_id: "GATESTEP".into(),
            step_name: "human_review".into(),
            gate_type: "human_review".into(),
            prompt: Some("line one\nline two".into()),
            timeout: None,
            options: vec![],
            plan_path: None,
            context: None,
            waiting_since: None,
        });
        settle(waiting)
    }

    /// A `gated` item whose gate was answered and whose run waits for a free slot.
    fn answered_waiting_for_a_slot() -> StatusEntry {
        let mut held = entry(QueueState::Gated, None);
        held.item.parked_reason = None;
        held.waiting_for_slot = Some(WaitingForSlot {
            run_id: "GATERUN3".into(),
            step_name: "review-stop".into(),
            answered_at: "2026-12-13T10:00:00Z".into(),
            pool: "agent".into(),
            step: "address-reviews".into(),
            answered_gate: Some("review-stop".into()),
        });
        held
    }

    fn parked_behind_another() -> StatusEntry {
        let mut waiting = entry(QueueState::Parked, None);
        waiting.item.parked_from = Some(ParkedFrom::Dependency);
        settle(waiting)
    }

    /// The WAITS ON cell of `queue status` adds ` (a person's)` when no agent may answer the
    /// item's request now, and nothing when one may or nothing was read (#4514).
    #[test]
    fn status_text_marks_a_request_no_agent_may_answer() {
        let e = at_a_gate(QueueState::Gated);
        let may = |allowed: bool| {
            let mut map = HashMap::new();
            map.insert(
                e.item.id.clone(),
                queue::watch::AgentMay {
                    allowed,
                    kinds: vec![],
                    reason: (!allowed).then(|| "refused for an agent".to_string()),
                },
            );
            map
        };
        let row = |map: &HashMap<String, queue::watch::AgentMay>| {
            render_status_text_with(std::slice::from_ref(&e), true, map, Painter::new(false))
                .lines()
                .nth(1)
                .unwrap()
                .to_string()
        };
        assert!(
            row(&may(false)).ends_with(" (a person's)"),
            "{}",
            row(&may(false))
        );
        assert!(
            !row(&may(true)).contains("(a person's)"),
            "{}",
            row(&may(true))
        );
        assert!(!row(&HashMap::new()).contains("(a person's)"));
    }

    /// `display.label` and `display.detail` agree with the row `queue status` prints (#4264):
    /// the detail is its WAITS ON text, and the label goes with its STATE word.
    #[test]
    fn display_matches_the_status_row() {
        let mut sign_off = entry(QueueState::Parked, Some(SignOff::Needed));
        sign_off.item.parked_from = Some(ParkedFrom::Merge);
        let sign_off = settle(sign_off);
        for (e, word, label) in [
            (run_ended(), "running", "Running"),
            (at_a_gate(QueueState::Gated), "gated", "Waiting at a gate"),
            (answered_waiting_for_a_slot(), "ready", "Ready to start"),
            (
                parked_behind_another(),
                "waiting",
                "Waiting on another item",
            ),
            (being_fixed(), "waiting", "Being fixed"),
            (waiting_after(), "pending", "Queued"),
            (sign_off, "sign-off", "Needs sign-off"),
            (
                waiting_for_pool(QueueState::Merging, "db", "migrate"),
                "merging",
                "Merging",
            ),
            (entry(QueueState::Merged, None), "merged", "Merged"),
        ] {
            let text = render_status_text(std::slice::from_ref(&e), true, Painter::new(false));
            let row = text.lines().nth(1).unwrap();
            let shown = queue::display::display(&e);
            let detail = shown.detail.unwrap_or_else(|| "-".into());
            assert!(row.ends_with(&format!(" {detail}")), "{row} / {detail}");
            assert_eq!(row.split_whitespace().nth(3), Some(word), "{row}");
            assert_eq!(shown.label, label, "{row}");
        }
    }

    #[test]
    fn status_text_colors_each_state() {
        const RED: &str = "\x1b[31m";
        const YELLOW: &str = "\x1b[33m";
        const CYAN: &str = "\x1b[36m";
        const DIM: &str = "\x1b[2m";
        let cases = [
            (entry(QueueState::Parked, None), RED, "failed   "),
            (
                entry(QueueState::Parked, Some(SignOff::Needed)),
                RED,
                "sign-off ",
            ),
            (entry(QueueState::Failed, None), RED, "failed   "),
            (at_a_gate(QueueState::Gated), YELLOW, "gated    "),
            // An answered gate waiting for a slot reads as ready, in ready's color (#3867).
            (answered_waiting_for_a_slot(), "", "ready    "),
            // Only a gate conductor decides itself (`pr_checks`, `quality_gate`) is open.
            (entry(QueueState::Gated, None), CYAN, "gated    "),
            (merging_at_a_gate(), YELLOW, "merging  "),
            (entry(QueueState::Merging, None), CYAN, "merging  "),
            (entry(QueueState::Running, None), CYAN, "running  "),
            // Its run ended: nothing is in progress until the runner catches up (#3951).
            (run_ended(), DIM, "running  "),
            (entry(QueueState::Approved, None), "", "approved "),
            (entry(QueueState::Preparing, None), CYAN, "preparing"),
            (entry(QueueState::Prepared, None), "", "prepared "),
            (entry(QueueState::Ready, None), "", "ready    "),
            (entry(QueueState::Pending, None), DIM, "pending  "),
            (parked_behind_another(), DIM, "waiting  "),
            (being_fixed(), DIM, "waiting  "),
            (waiting_after(), DIM, "pending  "),
            (entry(QueueState::Merged, None), DIM, "merged   "),
            (entry(QueueState::Cancelled, None), DIM, "cancelled"),
        ];
        for (e, code, cell) in &cases {
            let text = render_status_text(std::slice::from_ref(e), true, Painter::new(true));
            if code.is_empty() {
                assert!(!text.contains('\x1b'), "{text:?}");
                assert!(text.contains(&format!(" {cell} main")), "{text:?}");
            } else {
                assert!(
                    text.contains(&format!(" {code}{cell}\x1b[0m main")),
                    "{text:?}"
                );
                assert_eq!(text.matches('\x1b').count(), 2, "{text:?}");
            }
        }

        let entries: Vec<_> = cases.into_iter().map(|(e, _, _)| e).collect();
        for all in [false, true] {
            let colored = render_status_text(&entries, all, Painter::new(true));
            assert_eq!(
                anstream::adapter::strip_str(&colored).to_string(),
                render_status_text(&entries, all, Painter::new(false))
            );
        }
    }

    #[test]
    fn status_text_links_the_evidence_of_an_item_closed_as_already_fixed() {
        let mut closed = entry(QueueState::Closed, None);
        closed.item.parked_reason = None;
        closed.item.already_fixed = Some(conductor_core::queue::AlreadyFixed {
            run_id: "01RUN".into(),
            base: "main".into(),
            fixed_by: None,
            comment_url: Some("https://x/issues/7#issuecomment-9".into()),
        });
        let text = render_status_text(&[closed], true, Painter::new(false));
        assert!(
            text.contains("closed as already fixed (evidence: https://x/issues/7#issuecomment-9)"),
            "{text}"
        );
    }

    #[test]
    fn status_text_hides_and_counts_finished_items_without_all() {
        let running = entry(QueueState::Running, None);
        let merged = entry(QueueState::Merged, None);
        let cancelled = entry(QueueState::Cancelled, None);

        let entries = [merged.clone(), running.clone(), cancelled.clone()];
        let text = plain_text(&entries);
        assert_eq!(text.lines().count(), 3, "{text}");
        assert!(text.contains("running"), "{text}");
        assert!(
            !text.contains("merged") && !text.contains("cancelled"),
            "{text}"
        );
        assert!(
            text.ends_with("\n2 finished items hidden (use --all to show them)"),
            "{text}"
        );

        let text = plain_text(&[merged.clone(), running.clone()]);
        assert!(
            text.ends_with("\n1 finished item hidden (use --all to show it)"),
            "{text}"
        );

        let text = render_status_text(&entries, true, Painter::new(false));
        assert_eq!(text.lines().count(), 4, "{text}");
        assert!(
            text.contains("merged") && text.contains("cancelled"),
            "{text}"
        );
        assert!(!text.contains("hidden"), "{text}");

        assert!(!plain_text(&[running]).contains("hidden"));

        assert_eq!(
            plain_text(&[merged, cancelled]),
            "No unfinished items in the queue.\n\
             2 finished items hidden (use --all to show them)"
        );
    }

    /// A preparing item, and one gated during prepare, show their `prepare-merge` run (#4217).
    #[test]
    fn status_text_shows_the_prepare_run_of_a_preparing_item() {
        for state in [QueueState::Preparing, QueueState::Gated] {
            let mut e = entry(state, None);
            e.item.merge_run_id = None;
            e.item.prepare_run_id = Some("PREPARE3".into());
            let text = plain_text(&[e]);
            assert!(text.contains("PREPARE3"), "{text}");
            assert!(!text.contains("TICKETRU"), "{text}");
        }
        let prepared = entry(QueueState::Prepared, None);
        let text = plain_text(&[prepared]);
        assert!(text.contains("prepared"), "{text}");
        assert!(text.contains("TICKETRU"), "{text}");
    }

    #[test]
    fn status_text_shows_a_merge_waiting_for_a_person() {
        let waiting = merging_at_a_gate();
        let text = plain_text(&[waiting]);
        assert!(text.contains("merging"), "{text}");
        assert!(
            text.contains(
                "a person, at gate human_review (conductor workflow gate-approve GATERUN3 \
                 --step-id GATESTEP)"
            ),
            "{text}"
        );
        assert_eq!(text.lines().count(), 2, "the prompt is not shown: {text}");

        let merging = plain_text(&[entry(QueueState::Merging, None)]);
        assert!(!merging.contains("a person"), "{merging}");
    }

    #[test]
    fn status_text_shows_the_merge_run_and_marks_a_sign_off_park() {
        let merging = plain_text(&[entry(QueueState::Merging, None)]);
        assert!(
            merging.contains("merging") && merging.contains("MERGERUN"),
            "{merging}"
        );
        assert!(!merging.contains("TICKETRU"), "{merging}");

        let parked = plain_text(&[entry(QueueState::Parked, Some(SignOff::Needed))]);
        assert!(
            parked.contains("sign-off") && parked.contains("needs sign-off"),
            "{parked}"
        );
        assert!(parked.contains("TICKETRU"), "{parked}");

        let plain = plain_text(&[entry(QueueState::Parked, None)]);
        assert!(
            plain.contains("failed") && !plain.contains("parked"),
            "{plain}"
        );
    }

    /// People read "failed" with the reason and the command; the JSON state stays `parked`.
    #[test]
    fn status_text_shows_a_failed_item_with_its_retry_command() {
        let mut failed = entry(QueueState::Parked, None);
        failed.item.parked_reason = Some("failed at verify: boom".into());
        failed.retry = Some(RetryPlan {
            options: vec![
                RetryOption {
                    action: RetryAction::Resume,
                    from_step: Some("verify".into()),
                    description: "Resumes".into(),
                    option: None,
                },
                RetryOption {
                    action: RetryAction::StartOver,
                    from_step: None,
                    description: "Starts over".into(),
                    option: None,
                },
            ],
            hand_step: None,
        });
        let text = plain_text(std::slice::from_ref(&failed));
        assert!(
            text.ends_with(
                "failed at verify: boom; retry: conductor queue retry alpha#7 --from-step verify"
            ),
            "{text}"
        );
        assert!(!text.contains("parked"), "{text}");

        let json = conductor_core::queue::status_json(&[failed], &RunnerStatus::default());
        assert_eq!(json["items"][0]["state"], "parked");
        assert_eq!(json["items"][0]["retry"]["options"][0]["action"], "resume");
    }

    #[test]
    fn status_text_shows_dependency_parks_and_pending_resumes() {
        let mut waiting = parked_behind_another();
        waiting.item.parked_reason = Some("waiting on alpha#3".into());
        let text = plain_text(&[waiting]);
        assert!(
            text.contains("waiting ") && text.ends_with("waiting on alpha#3"),
            "{text}"
        );

        let mut resuming = entry(QueueState::Ready, None);
        resuming.item.parked_reason = None;
        resuming.item.resume_from_step = Some("verify".into());
        let text = plain_text(&[resuming]);
        assert!(text.contains("resume from step verify"), "{text}");
    }

    #[test]
    fn status_text_names_the_merge_a_ready_item_waits_for() {
        let mut held = entry(QueueState::Ready, None);
        held.item.parked_reason = None;
        held.waiting_for_merge = Some(WaitingForMerge {
            item_id: "j".into(),
            repo_slug: "alpha".into(),
            source_id: "298".into(),
            base_branch: "main".into(),
            state: QueueState::Merging,
            pr_number: Some(12),
            answered_step: None,
        });
        let text = plain_text(std::slice::from_ref(&held));
        assert!(text.contains("ready"), "{text}");
        assert!(text.ends_with("waiting for #298 to merge"), "{text}");

        held.item.resume_from_step = Some("verify".into());
        let text = plain_text(&[held]);
        assert!(
            text.ends_with("waiting for #298 to merge, then resume from step verify"),
            "{text}"
        );
    }

    #[test]
    fn status_text_names_the_merge_an_answered_one_waits_for() {
        let mut held = entry(QueueState::Merging, None);
        held.item.parked_reason = None;
        let mut ahead = WaitingForMerge {
            item_id: "j".into(),
            repo_slug: held.item.repo_slug.clone(),
            source_id: "298".into(),
            base_branch: "main".into(),
            state: QueueState::Merging,
            pr_number: Some(12),
            answered_step: Some("human_review".into()),
        };
        held.waiting_for_merge = Some(ahead.clone());
        let text = plain_text(std::slice::from_ref(&held));
        assert!(
            text.ends_with("answered at gate human_review; waiting for #298 to merge"),
            "{text}"
        );

        ahead.repo_slug = "beta".into();
        held.waiting_for_merge = Some(ahead);
        let text = plain_text(&[held]);
        assert!(text.ends_with("waiting for beta#298 to merge"), "{text}");
    }

    #[test]
    fn status_text_shows_an_answered_run_waiting_for_a_slot() {
        let held = answered_waiting_for_a_slot();
        assert_eq!(held.shown_state(), "ready");
        assert!(!held.needs_person());
        let text = plain_text(std::slice::from_ref(&held));
        assert!(text.contains(" ready     main"), "{text}");
        assert!(!text.contains("gated"), "{text}");
        assert!(
            text.ends_with("answered at gate review-stop; waiting for a free slot"),
            "{text}"
        );

        let json = conductor_core::queue::status_json(&[held], &RunnerStatus::default());
        assert_eq!(json["items"][0]["state"], "gated");
        assert_eq!(json["items"][0]["needs_person"], false);
        assert_eq!(
            json["items"][0]["waiting_for_slot"],
            serde_json::json!({
                "run_id": "GATERUN3",
                "step_name": "review-stop",
                "answered_at": "2026-12-13T10:00:00Z",
                "pool": "agent",
                "step": "address-reviews",
                "answered_gate": "review-stop",
            })
        );
        let plain = entry(QueueState::Gated, None);
        let json = conductor_core::queue::status_json(&[plain], &RunnerStatus::default());
        assert!(json["items"][0]["waiting_for_slot"].is_null());
    }

    /// An item of `state` whose run waits for `pool` at `step` with no gate involved (#4094).
    fn waiting_for_pool(state: QueueState, pool: &str, step: &str) -> StatusEntry {
        let mut waits = entry(state, None);
        waits.item.parked_reason = None;
        waits.waiting_for_slot = Some(WaitingForSlot {
            run_id: "RUN3".into(),
            step_name: step.into(),
            answered_at: "2026-12-13T10:00:00Z".into(),
            pool: pool.into(),
            step: step.into(),
            answered_gate: None,
        });
        waits
    }

    #[test]
    fn status_text_names_the_pool_and_step_a_run_waits_for() {
        for (state, shown, pool, step, want) in [
            (
                QueueState::Gated,
                "ready",
                "simulator",
                "verify",
                "waiting for simulator (verify)",
            ),
            (
                QueueState::Gated,
                "ready",
                "agent",
                "fix-verify",
                "waiting for a free slot (fix-verify)",
            ),
            (
                QueueState::Merging,
                "merging",
                "simulator",
                "merged-suites",
                "waiting for simulator (merged-suites)",
            ),
        ] {
            let waits = waiting_for_pool(state, pool, step);
            assert_eq!(waits.shown_state(), shown);
            let text = plain_text(std::slice::from_ref(&waits));
            assert!(text.ends_with(want), "{text}");
            assert!(!text.contains("answered at gate"), "{text}");

            let json = conductor_core::queue::status_json(&[waits], &RunnerStatus::default());
            let slot = &json["items"][0]["waiting_for_slot"];
            assert_eq!((&slot["pool"], &slot["step"]), (&pool.into(), &step.into()));
            assert!(slot["answered_gate"].is_null());
        }
    }

    #[test]
    fn empty_queue_and_empty_add_have_messages() {
        assert_eq!(plain_text(&[]), "Queue is empty.");
        assert_eq!(
            render_add_report(&AddReport::default()),
            "Nothing to queue."
        );
    }

    #[test]
    fn an_add_report_names_a_base_the_add_chose() {
        let report = AddReport {
            base_branch: "release/0.37.0".into(),
            base_note: Some("the milestone's release branch".into()),
            ..AddReport::default()
        };
        assert_eq!(
            render_add_report(&report),
            "base: release/0.37.0 (the milestone's release branch)\nNothing to queue."
        );
    }

    #[test]
    fn an_add_report_names_unresolved_blockers_and_probable_typos() {
        let note = |reason: &str| queue::Skipped {
            ticket: "alpha#1".into(),
            reason: reason.into(),
        };
        let report = AddReport {
            held_by: vec![note("o/r#2 is open; that repo isn't registered")],
            blocker_warnings: vec![note("part 3 isn't known")],
            ..AddReport::default()
        };
        assert_eq!(
            render_add_report(&report),
            "alpha#1 waits: o/r#2 is open; that repo isn't registered\n\
             `conductor queue approve <ticket>` starts a ticket without such a blocker.\n\
             Warning: alpha#1: part 3 isn't known"
        );
    }

    #[test]
    fn a_blocker_warning_is_a_line_under_its_item() {
        let mut item = entry(QueueState::Ready, None);
        item.blocker_warnings = vec!["part 3 isn't known".into()];
        assert!(plain_text(&[item]).ends_with("\n     Warning: part 3 isn't known"));
    }

    /// One send-back of an item, for `text`.
    fn send_back(text: &str) -> ItemSendBack {
        ItemSendBack {
            from: "merge".into(),
            to: "prepare".into(),
            run_id: Some("MERGERUN2".into()),
            at: "2026-12-24T12:00:00+00:00".into(),
            kind: "conflict".into(),
            text: text.into(),
            files: vec!["src/a.rs".into()],
            checks: vec![],
        }
    }

    #[test]
    fn status_text_says_how_often_and_why_an_item_was_sent_back() {
        let mut item = entry(QueueState::Preparing, None);
        assert!(!plain_text(std::slice::from_ref(&item)).contains("Sent back"));
        item.item.send_backs = vec![send_back("the first reason")];
        let text = plain_text(std::slice::from_ref(&item));
        let line = text.lines().last().unwrap();
        assert!(
            line.starts_with("     Sent back to prepare 1 time, last 2026-12-2"),
            "{line}"
        );
        assert!(line.ends_with(": the first reason"), "{line}");

        item.item.send_backs.push(send_back("the second reason"));
        let text = plain_text(std::slice::from_ref(&item));
        let line = text.lines().last().unwrap();
        assert!(
            line.contains("Sent back to prepare 2 times, last "),
            "{line}"
        );
        assert!(line.ends_with(": the second reason"), "{line}");

        // Nothing under a finished item.
        item.item.state = QueueState::Merged;
        let text = render_status_text(&[item], true, Painter::new(false));
        assert!(!text.contains("Sent back"), "{text}");
    }

    #[test]
    fn status_json_lists_the_send_backs_of_an_item_that_has_some() {
        let mut item = entry(QueueState::Preparing, None);
        let shown = |e: &StatusEntry| {
            let json = queue::status_json(std::slice::from_ref(e), &RunnerStatus::default());
            json["items"][0].clone()
        };
        assert_eq!(shown(&item).get("send_backs"), None);
        item.item.send_backs = vec![send_back("the base moved")];
        assert_eq!(
            shown(&item)["send_backs"],
            serde_json::json!([{
                "from": "merge",
                "to": "prepare",
                "run_id": "MERGERUN2",
                "at": "2026-12-24T12:00:00+00:00",
                "kind": "conflict",
                "text": "the base moved",
                "files": ["src/a.rs"],
                "checks": [],
            }])
        );
    }

    #[test]
    fn an_add_report_says_which_tickets_will_be_held_and_why() {
        let holds = [
            (
                "conductor-ai#12",
                vec![queue::start_hold::TicketHold::UntrustedAuthor {
                    author: Some("octocat".into()),
                    author_association: Some("NONE".into()),
                    changed_since_approval: false,
                }],
            ),
            (
                "conductor-ai#13",
                vec![queue::start_hold::TicketHold::NeedsTriage],
            ),
        ];
        let report = AddReport {
            will_be_held: holds
                .iter()
                .map(|(label, holds)| queue::Skipped {
                    ticket: label.to_string(),
                    reason: queue::start_hold::add_reason(label, holds).unwrap(),
                })
                .collect(),
            ..AddReport::default()
        };
        assert_eq!(
            render_add_report(&report),
            "conductor-ai#12 will be held: written by octocat, who isn't a trusted author of \
             this repo. Once you have read it: conductor queue approve conductor-ai#12\n\
             conductor-ai#13 will be held: it has the label needs-triage"
        );
    }

    #[test]
    fn an_add_report_without_a_base_note_has_no_base_line() {
        let report = AddReport {
            base_branch: "main".into(),
            ..AddReport::default()
        };
        assert_eq!(render_add_report(&report), "Nothing to queue.");
    }

    /// alpha#7 pending on main, alpha#8 merged on main and beta#9 failed on release/1.0, in a
    /// database that knows both repos.
    fn two_repos() -> (Connection, Config, Vec<StatusEntry>) {
        let conn = create_test_conn();
        insert_test_repo(&conn, "r1", "alpha", "/tmp/cli-status-alpha");
        insert_test_repo(&conn, "r2", "beta", "/tmp/cli-status-beta");
        let pending = entry(QueueState::Pending, None);
        let mut merged = entry(QueueState::Merged, None);
        merged.item.ticket_source_id = "8".into();
        merged.item.position = 1;
        let mut failed = entry(QueueState::Parked, None);
        failed.item.parked_from = Some(ParkedFrom::Run);
        failed.item.parked_reason = Some("step implement failed".into());
        failed.item.repo_slug = "beta".into();
        failed.item.ticket_source_id = "9".into();
        failed.item.base_branch = "release/1.0".into();
        failed.item.position = 2;
        (
            conn,
            Config::default(),
            vec![pending, merged, settle(failed)],
        )
    }

    /// `queue status` with `request` over `entries`, without color.
    fn status_of(
        conn: &Connection,
        config: &Config,
        request: &StatusRequest,
        entries: &[StatusEntry],
    ) -> String {
        render_status(
            conn,
            config,
            request,
            entries.to_vec(),
            &RunnerStatus::default(),
            &queue::watch::WatchModeStatus::off(),
            Painter::new(false),
        )
        .unwrap()
    }

    fn request(
        conn: &Connection,
        config: &Config,
        json: bool,
        filter: queue::StatusFilter,
    ) -> StatusRequest {
        StatusRequest {
            json,
            filter: filter.resolve(conn, config).unwrap(),
            ..Default::default()
        }
    }

    /// The `repo#ticket` of each item of `queue status --json` for `filter`.
    fn json_items(
        conn: &Connection,
        config: &Config,
        filter: queue::StatusFilter,
        entries: &[StatusEntry],
    ) -> Vec<String> {
        let text = status_of(conn, config, &request(conn, config, true, filter), entries);
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        json["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                let field = |key: &str| item[key].as_str().unwrap().to_string();
                format!("{}#{}", field("repo"), field("ticket"))
            })
            .collect()
    }

    fn status_filter(repos: &[&str], base: Option<&str>, open: bool) -> queue::StatusFilter {
        queue::StatusFilter {
            repos: repos.iter().map(|r| r.to_string()).collect(),
            base: base.map(str::to_string),
            open,
        }
    }

    #[test]
    fn without_the_new_options_the_status_text_and_json_are_as_before() {
        let (conn, config, entries) = two_repos();
        let runner = RunnerStatus::default();
        let mode = queue::watch::WatchModeStatus::off();
        for all in [false, true] {
            let request = StatusRequest {
                all,
                ..Default::default()
            };
            // What the handler printed before the options: the runner, the watch mode and the
            // table, each on its own line.
            let agent_may = queue::agent_may_of_entries(&conn, &config, &entries, Utc::now());
            let before = format!(
                "{}\nWatch mode: {}\n{}\n",
                render_runner(&runner, Utc::now()),
                mode.line(),
                render_status_text_with(&entries, all, &agent_may, Painter::new(false))
            );
            assert_eq!(status_of(&conn, &config, &request, &entries), before);
        }

        let request = StatusRequest {
            json: true,
            ..Default::default()
        };
        let handling =
            conductor_core::needs_you::agent_handling_by_item_or_empty(&conn, &config, Utc::now());
        let agent_may = queue::agent_may_of_entries(&conn, &config, &entries, Utc::now());
        let mut before = queue::status_json_with(&entries, &runner, &mode, &handling, &agent_may);
        queue::branch_suites::add_to_status_json(&conn, &mut before).unwrap();
        let before = format!("{}\n", serde_json::to_string_pretty(&before).unwrap());
        assert_eq!(status_of(&conn, &config, &request, &entries), before);
        // Every item, the merged one too.
        assert_eq!(
            json_items(&conn, &config, queue::StatusFilter::default(), &entries),
            ["alpha#7", "alpha#8", "beta#9"]
        );
    }

    #[test]
    fn repo_base_and_open_each_keep_the_right_items_alone_and_together() {
        let (conn, config, entries) = two_repos();
        let items = |filter| json_items(&conn, &config, filter, &entries);
        assert_eq!(items(status_filter(&["beta"], None, false)), ["beta#9"]);
        assert_eq!(
            items(status_filter(&["alpha", "beta"], None, false)),
            ["alpha#7", "alpha#8", "beta#9"]
        );
        assert_eq!(
            items(status_filter(&[], Some("main"), false)),
            ["alpha#7", "alpha#8"]
        );
        assert_eq!(items(status_filter(&[], None, true)), ["alpha#7", "beta#9"]);
        assert_eq!(
            items(status_filter(&["alpha"], Some("main"), true)),
            ["alpha#7"]
        );
        assert_eq!(
            items(status_filter(&["beta"], Some("main"), false)),
            Vec::<String>::new()
        );

        // The text table keeps the repo's items only.
        let text = status_of(
            &conn,
            &config,
            &request(&conn, &config, false, status_filter(&["beta"], None, false)),
            &entries,
        );
        assert!(text.contains("beta#9"), "{text}");
        assert!(!text.contains("alpha#7"), "{text}");

        let unknown = status_filter(&["nope"], None, false)
            .resolve(&conn, &config)
            .unwrap_err()
            .to_string();
        assert!(unknown.contains("nope"), "{unknown}");
    }

    #[test]
    fn brief_text_has_one_line_per_unfinished_item() {
        let (conn, config, entries) = two_repos();
        let request = StatusRequest {
            brief: true,
            ..Default::default()
        };
        let text = status_of(&conn, &config, &request, &entries);
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].starts_with("Queue runner:"), "{text}");
        assert!(lines[1].starts_with("Watch mode:"), "{text}");
        assert_eq!(lines.len(), 5, "{text}");
        assert!(lines[2].starts_with("0    alpha#7"), "{text}");
        assert!(lines[2].contains("pending"), "{text}");
        assert!(lines[3].starts_with("2    beta#9"), "{text}");
        assert!(lines[3].contains("failed"), "{text}");
        assert!(lines[3].contains("step implement failed"), "{text}");
        assert_eq!(lines[4], "1 finished item left out");
        assert!(!text.contains("alpha#8"), "{text}");
    }

    #[test]
    fn brief_json_has_the_unfinished_items_with_the_brief_fields() {
        let (conn, config, entries) = two_repos();
        let request = StatusRequest {
            json: true,
            brief: true,
            ..Default::default()
        };
        let json: serde_json::Value =
            serde_json::from_str(&status_of(&conn, &config, &request, &entries)).unwrap();
        let tickets: Vec<&str> = json["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["ticket"].as_str().unwrap())
            .collect();
        assert_eq!(tickets, ["alpha#7", "beta#9"]);
        assert_eq!(json["items"][1]["state"], "failed");
        assert_eq!(json["items"][1]["reason"], "step implement failed");
        assert_eq!(json["runner"]["running"], false);
        assert!(json.get("watch_mode").is_some(), "{json}");
    }

    /// [`two_repos`] with alpha's main held (current), and alpha's release/0.9 and beta's
    /// release/0.8 with nothing to do, on record.
    fn two_repos_with_bases() -> (Connection, Config, Vec<StatusEntry>) {
        let (conn, config, entries) = two_repos();
        queue::seed_passed_base(&conn, "r1", "main", |s| {
            s.held_at = Some("2026-06-01T12:00:00Z".into())
        });
        queue::seed_passed_base(&conn, "r1", "release/0.9", |_| {});
        queue::seed_passed_base(&conn, "r2", "release/0.8", |_| {});
        (conn, config, entries)
    }

    /// `repo base` of each entry of `branch_suites` in `queue status --json` for `request`;
    /// `None` when the key is left out.
    fn json_suite_bases(
        conn: &Connection,
        config: &Config,
        request: &StatusRequest,
        entries: &[StatusEntry],
    ) -> Option<Vec<String>> {
        let json: serde_json::Value =
            serde_json::from_str(&status_of(conn, config, request, entries)).unwrap();
        queue::suite_bases(&json)
    }

    #[test]
    fn the_status_text_lists_the_current_bases_and_how_many_were_left_out() {
        let (conn, config, entries) = two_repos_with_bases();
        for brief in [false, true] {
            let request = StatusRequest {
                brief,
                ..Default::default()
            };
            let text = status_of(&conn, &config, &request, &entries);
            assert!(
                text.contains("\nDevice suites on base branches:\n"),
                "{text}"
            );
            assert!(text.contains("alpha main: "), "{text}");
            assert!(!text.contains("release/0.9"), "{text}");
            assert!(!text.contains("release/0.8"), "{text}");
            assert!(
                text.ends_with("\n2 bases with nothing to do left out (--all shows them)\n"),
                "{text}"
            );
        }
    }

    #[test]
    fn the_status_text_with_all_lists_every_base_without_the_count() {
        let (conn, config, entries) = two_repos_with_bases();
        let request = StatusRequest {
            all: true,
            ..Default::default()
        };
        let text = status_of(&conn, &config, &request, &entries);
        for base in ["alpha main: ", "alpha release/0.9: ", "beta release/0.8: "] {
            assert!(text.contains(base), "{base}: {text}");
        }
        assert!(!text.contains("left out (--all shows them)"), "{text}");
    }

    #[test]
    fn the_status_text_has_no_device_suites_block_when_no_base_is_on_record() {
        let (conn, config, entries) = two_repos();
        for all in [false, true] {
            let request = StatusRequest {
                all,
                ..Default::default()
            };
            let text = status_of(&conn, &config, &request, &entries);
            assert!(!text.contains("Device suites"), "{text}");
        }
        // With a base on record that has nothing to do, only the heading and the count.
        queue::seed_passed_base(&conn, "r2", "release/0.8", |_| {});
        let text = status_of(&conn, &config, &StatusRequest::default(), &entries);
        assert!(
            text.ends_with(
                "\nDevice suites on base branches:\n\
                 1 base with nothing to do left out (--all shows them)\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn the_status_json_forms_list_every_base_or_only_the_current_ones() {
        let (conn, config, entries) = two_repos_with_bases();
        let every = ["alpha main", "alpha release/0.9", "beta release/0.8"];
        for all in [false, true] {
            let request = StatusRequest {
                json: true,
                all,
                ..Default::default()
            };
            assert_eq!(
                json_suite_bases(&conn, &config, &request, &entries).unwrap(),
                every,
                "all {all}"
            );
        }
        let brief = StatusRequest {
            json: true,
            brief: true,
            ..Default::default()
        };
        let open = request(&conn, &config, true, status_filter(&[], None, true));
        for request in [&brief, &open] {
            assert_eq!(
                json_suite_bases(&conn, &config, request, &entries).unwrap(),
                ["alpha main"]
            );
        }
        // No current base: no key.
        let (conn, config, entries) = two_repos();
        queue::seed_passed_base(&conn, "r1", "release/0.9", |_| {});
        let open = request(&conn, &config, true, status_filter(&[], None, true));
        for request in [&brief, &open] {
            assert_eq!(json_suite_bases(&conn, &config, request, &entries), None);
        }
    }

    #[test]
    fn repo_and_base_narrow_the_bases_of_the_status_text() {
        let (conn, config, entries) = two_repos_with_bases();
        let text_for = |filter| {
            status_of(
                &conn,
                &config,
                &request(&conn, &config, false, filter),
                &entries,
            )
        };
        let beta = text_for(status_filter(&["beta"], None, false));
        assert!(!beta.contains("alpha main: "), "{beta}");
        assert!(
            beta.ends_with("\n1 base with nothing to do left out (--all shows them)\n"),
            "{beta}"
        );
        let main = text_for(status_filter(&[], Some("main"), false));
        assert!(main.contains("alpha main: "), "{main}");
        assert!(!main.contains("left out (--all shows them)"), "{main}");

        let all = StatusRequest {
            all: true,
            ..request(
                &conn,
                &config,
                false,
                status_filter(&["alpha"], None, false),
            )
        };
        let alpha = status_of(&conn, &config, &all, &entries);
        assert!(alpha.contains("alpha release/0.9: "), "{alpha}");
        assert!(!alpha.contains("beta release/0.8"), "{alpha}");
    }
}
