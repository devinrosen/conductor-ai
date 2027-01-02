//! Reading a workflow step's agent log: resolve which log belongs to a step, then
//! render it as the final result, a bounded tail, the full file, or a timeline.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use rusqlite::Connection;

use super::output_excerpt::{flow_output_excerpt, step_has_output_error};
use super::placeholder_scan::PROMPT_WARNING_PREFIX;
use super::{is_workflow_call_step, WorkflowRunStep, WorkflowStepStatus};
use crate::agent::timeline::{load_timeline_at, parse_time};
use crate::agent::{
    final_result_text, load_timeline, AgentManager, CommandState, ProgressCount, StepTimeline,
    TimelineCommand, TimelineRunFacts,
};
use crate::error::{ConductorError, Result};

const DEFAULT_TAIL_LINES: usize = 20;
const MAX_TAIL_LINES: usize = 200;
/// Longest a single tail line may be before it is cut.
const MAX_LINE_BYTES: usize = 4 * 1024;
/// Cap on the whole tail output; older lines are dropped first.
const MAX_TAIL_BYTES: usize = 100 * 1024;
/// Commands shorter than this are counted, not listed, in the timeline.
const MIN_LISTED_COMMAND_MS: i64 = 1000;

/// How much of a step's log to return.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepLogMode {
    /// Only the agent's final result message, with a short header.
    Result,
    /// The last `lines` log messages, bounded in size.
    Tail { lines: usize },
    /// The whole log file.
    Full,
    /// The prompt the agent was given, as stored on its run, with its length.
    Prompt,
    /// Where the step's time went: the agent's text updates with the commands between
    /// them and their durations.
    Timeline,
}

impl StepLogMode {
    /// Parse the `mode` and `lines` arguments. `mode` defaults to `result`; `lines`
    /// defaults to 20 and is clamped to 1..=200 (it only matters for `tail`).
    pub fn parse(mode: Option<&str>, lines: Option<usize>) -> Result<Self> {
        let lines = lines.unwrap_or(DEFAULT_TAIL_LINES).clamp(1, MAX_TAIL_LINES);
        match mode.unwrap_or("result") {
            "result" => Ok(Self::Result),
            "tail" => Ok(Self::Tail { lines }),
            "full" => Ok(Self::Full),
            "prompt" => Ok(Self::Prompt),
            "timeline" => Ok(Self::Timeline),
            other => Err(ConductorError::Workflow(format!(
                "Invalid mode '{other}': expected one of 'result', 'tail', 'full', 'prompt', 'timeline'"
            ))),
        }
    }
}

/// Where a step's log comes from.
#[derive(Debug, Clone)]
pub enum StepLogSource {
    /// An agent step: the log of its child agent run.
    Agent {
        child_run_id: String,
        log_path: PathBuf,
        /// The agent run's stored result text, used when the log has no result event.
        agent_result_text: Option<String>,
        /// The prompt the agent run was started with: its first `prompt` event. `None`
        /// for runs that stored none (older runs, other runtimes, a failed spawn).
        prompt: Option<String>,
        /// Run-time warnings about the prompt (`Prompt warning: …` system events).
        prompt_warnings: Vec<String>,
        /// What the timeline needs from the agent run's row.
        run_facts: TimelineRunFacts,
    },
    /// A script step: the capped stderr log runkon wrote for the attempt, recorded in
    /// the step row's `output_file`. `None` when the attempt left no log.
    Script { log_path: Option<PathBuf> },
}

/// The step a step-log request resolved to, and where its log lives.
#[derive(Debug, Clone)]
pub struct StepLogTarget {
    pub run_id: String,
    pub step: WorkflowRunStep,
    pub source: StepLogSource,
    /// The step failed on its FLOW_OUTPUT, so rendering adds an excerpt of the block.
    /// The excerpt is built at render time: it needs the log, and resolving only
    /// touches the database.
    pub output_error: bool,
}

/// Find the step named `step_name` in `run_id` (last iteration wins; among script
/// retry attempts of one iteration, the latest attempt wins) and its log. `mode` is
/// the mode the target will be rendered in: only `Prompt` loads the stored prompt.
pub fn resolve_step_log_target(
    conn: &Connection,
    run_id: &str,
    step_name: &str,
    mode: StepLogMode,
) -> Result<StepLogTarget> {
    super::get_workflow_run(conn, run_id)?
        .ok_or_else(|| ConductorError::WorkflowRunNotFound { id: run_id.into() })?;

    let step = super::get_workflow_steps(conn, run_id)?
        .into_iter()
        .filter(|s| s.step_name == step_name)
        .max_by(|a, b| {
            (a.iteration, a.retry_count, &a.started_at, &a.id).cmp(&(
                b.iteration,
                b.retry_count,
                &b.started_at,
                &b.id,
            ))
        })
        .ok_or_else(|| {
            ConductorError::Workflow(format!("Step '{step_name}' not found in run {run_id}"))
        })?;

    if step.role == runkon_flow::constants::STEP_ROLE_SCRIPT {
        let output_error = step_has_output_error(&step);
        let log_path = step.output_file.as_deref().map(PathBuf::from);
        return Ok(StepLogTarget {
            run_id: run_id.to_string(),
            step,
            source: StepLogSource::Script { log_path },
            output_error,
        });
    }

    // Gate and skipped steps have no child_run_id.
    let child_run_id = step.child_run_id.clone().ok_or_else(|| {
        ConductorError::Workflow(format!(
            "Step '{step_name}' has no agent run (gate steps and skipped steps do not produce logs)"
        ))
    })?;

    // `log_path` respects the run's log_file override.
    let run = AgentManager::new(conn)
        .get_run(&child_run_id)?
        .ok_or_else(|| ConductorError::Agent(format!("agent run not found: {child_run_id}")))?;
    let log_path = run.log_path()?;
    let output_error = step_has_output_error(&step);
    // Only `Prompt` mode shows the prompt or its warnings, so only it reads the events.
    let (prompt, prompt_warnings) = if mode == StepLogMode::Prompt {
        let events = AgentManager::new(conn)
            .list_events_for_run(&child_run_id)
            .map_err(|e| {
                ConductorError::Agent(format!(
                    "failed to read events for agent run {child_run_id}: {e}"
                ))
            })?;
        let prompt = events
            .iter()
            .find(|e| e.kind == crate::agent::types::EVENT_KIND_PROMPT)
            .map(|e| e.summary.clone());
        let warnings = events
            .iter()
            .filter(|e| {
                e.kind == crate::agent::types::EVENT_KIND_SYSTEM
                    && e.summary.starts_with(PROMPT_WARNING_PREFIX)
            })
            .map(|e| e.summary.clone())
            .collect();
        (prompt, warnings)
    } else {
        (None, Vec::new())
    };

    Ok(StepLogTarget {
        run_id: run_id.to_string(),
        step,
        source: StepLogSource::Agent {
            child_run_id,
            log_path,
            run_facts: TimelineRunFacts::from(&run),
            agent_result_text: run.result_text,
            prompt,
            prompt_warnings,
        },
        output_error,
    })
}

/// Render the target's log in the requested mode. Does file I/O only, except that it calls
/// `reread_step` with the step's ID when a script step's log file is not found, to read the
/// step's row again. No other case calls it.
pub fn render_step_log(
    target: &StepLogTarget,
    mode: StepLogMode,
    reread_step: impl FnOnce(&str) -> Result<Option<WorkflowRunStep>>,
) -> Result<String> {
    if let StepLogSource::Script { log_path } = &target.source {
        return render_script_log(target, log_path.as_deref(), mode, reread_step);
    }
    match mode {
        StepLogMode::Full => read_log(target),
        StepLogMode::Prompt => Ok(render_prompt(target)),
        StepLogMode::Timeline => {
            let timeline = read_timeline(target, Utc::now())?;
            Ok(format!(
                "{}{}",
                header(target, None),
                render_timeline(&timeline)
            ))
        }
        StepLogMode::Tail { lines } => {
            let excerpt = output_excerpt(target, || final_text(target));
            Ok(format!(
                "{}{}",
                header(target, excerpt.as_deref()),
                render_tail(&read_log(target)?, lines)
            ))
        }
        StepLogMode::Result => {
            let result = final_text(target);
            let excerpt = output_excerpt(target, || result.clone());
            let header = header(target, excerpt.as_deref());
            match result {
                Some(text) => Ok(format!("{header}--- result ---\n{text}\n")),
                None => {
                    let tail = render_tail(&read_log(target)?, DEFAULT_TAIL_LINES);
                    Ok(format!(
                        "{header}No result message yet (step still running or killed); showing the log tail.\n{tail}"
                    ))
                }
            }
        }
    }
}

/// Render the stored prompt with its length. This is the prompt conductor rendered
/// for the agent, before the session's startup context is prepended.
fn render_prompt(target: &StepLogTarget) -> String {
    let head = header(target, None);
    let StepLogSource::Agent {
        prompt,
        prompt_warnings,
        ..
    } = &target.source
    else {
        return head;
    };
    let mut out = head;
    for w in prompt_warnings {
        out.push_str(&format!("{w}\n"));
    }
    match prompt {
        Some(text) => out.push_str(&format!(
            "--- prompt ({} chars, {} lines; as rendered, before the startup context) ---\n{text}\n",
            text.chars().count(),
            text.lines().count()
        )),
        None => out.push_str("No stored prompt for this run.\n"),
    }
    out
}

/// The parsed FLOW_OUTPUT excerpt to show in the header; only for steps whose output failed to parse.
/// `result` is only evaluated when the gate is open, so healthy steps never read the log for it.
fn output_excerpt(
    target: &StepLogTarget,
    result: impl FnOnce() -> Option<String>,
) -> Option<String> {
    if !target.output_error {
        return None;
    }
    result().and_then(|t| flow_output_excerpt(&t))
}

/// The step's final result message: the log's last result event, else the stored text.
fn final_text(target: &StepLogTarget) -> Option<String> {
    match &target.source {
        StepLogSource::Agent {
            log_path,
            agent_result_text,
            ..
        } => final_result_text(log_path, agent_result_text.as_deref()),
        StepLogSource::Script { .. } => None,
    }
}

fn read_log(target: &StepLogTarget) -> Result<String> {
    let StepLogSource::Agent {
        child_run_id,
        log_path,
        ..
    } = &target.source
    else {
        return Err(not_an_agent_step(target));
    };
    std::fs::read_to_string(log_path)
        .map_err(|e| log_not_found(target, child_run_id, log_path, &e.to_string()))
}

fn read_timeline(target: &StepLogTarget, now: DateTime<Utc>) -> Result<StepTimeline> {
    let StepLogSource::Agent {
        child_run_id,
        log_path,
        run_facts,
        ..
    } = &target.source
    else {
        return Err(not_an_agent_step(target));
    };
    let timeline = load_timeline_at(log_path, run_facts, now).map_err(|e| {
        log_error(
            "Failed to read log",
            target,
            child_run_id,
            log_path,
            &e.to_string(),
        )
    })?;
    if !timeline.log_found {
        return Err(log_not_found(
            target,
            child_run_id,
            log_path,
            "no such file",
        ));
    }
    Ok(timeline)
}

fn not_an_agent_step(target: &StepLogTarget) -> ConductorError {
    ConductorError::Workflow(format!(
        "Step '{}' is not an agent step",
        target.step.step_name
    ))
}

fn log_not_found(
    target: &StepLogTarget,
    child_run_id: &str,
    log_path: &std::path::Path,
    reason: &str,
) -> ConductorError {
    log_error("Log file not found", target, child_run_id, log_path, reason)
}

/// An error about an agent step's log, naming the step, run, agent run and path.
fn log_error(
    problem: &str,
    target: &StepLogTarget,
    child_run_id: &str,
    log_path: &std::path::Path,
    reason: &str,
) -> ConductorError {
    ConductorError::Workflow(format!(
        "{problem} for step '{}' of run {} (agent run {}) at '{}': {reason}",
        target.step.step_name,
        target.run_id,
        child_run_id,
        log_path.display()
    ))
}

/// Render the totals, the progress count and each section with its commands.
fn render_timeline(timeline: &StepTimeline) -> String {
    let mut totals = vec![format!("total {}", fmt_ms(timeline.total_ms))];
    let share = timeline
        .commands_pct
        .map(|pct| format!(" ({pct}%)"))
        .unwrap_or_default();
    totals.push(format!("commands {}{share}", fmt_ms(timeline.commands_ms)));
    totals.push(format!("model {}", fmt_ms(timeline.model_ms)));
    if timeline.idle_ms > 0 {
        totals.push(format!("idle {}", fmt_ms(timeline.idle_ms)));
    }
    if let Some(turns) = timeline.turns {
        totals.push(format!("{turns} turns"));
    }
    if let Some(cost) = timeline.cost_usd {
        totals.push(format!("${cost:.2}"));
    }
    let mut out = format!("{}\n", totals.join(" · "));
    if timeline.started_at.is_none() {
        out.push_str("The log has no timestamps, so times are unknown.\n");
    }
    if let Some(progress) = &timeline.progress {
        out.push_str(&format!("{}\n", progress_line(progress)));
        for item in &progress.items {
            out.push_str(&format!("  {}. {}: {}\n", item.n, item.label, item.status));
        }
    }
    out.push_str("--- timeline ---\n");
    if timeline.sections.is_empty() {
        out.push_str("No text updates or commands yet.\n");
    }
    for section in &timeline.sections {
        out.push_str(&format!(
            "{} ({}) {}\n",
            section.offset_ms.map_or_else(|| "?".into(), fmt_offset),
            section.duration_ms.map_or_else(|| "?".into(), fmt_ms),
            section
                .heading
                .as_deref()
                .unwrap_or("(before the first update)")
        ));
        let (listed, short): (Vec<_>, Vec<_>) = section.commands.iter().partition(|c| is_listed(c));
        for command in listed {
            out.push_str(&format!("    {}\n", render_command(command)));
        }
        if !short.is_empty() {
            out.push_str(&format!("    + {} more under 1s\n", short.len()));
        }
    }
    out
}

/// Short finished commands are folded; anything unusual is always listed.
fn is_listed(command: &TimelineCommand) -> bool {
    command.state != CommandState::Done
        || command
            .duration_ms
            .is_none_or(|ms| ms >= MIN_LISTED_COMMAND_MS)
}

fn render_command(command: &TimelineCommand) -> String {
    let duration = command
        .duration_ms
        .map_or_else(|| "time unknown".into(), fmt_ms);
    let state = match command.state {
        CommandState::Done => "",
        CommandState::Running => " (running)",
        CommandState::Failed => " (failed)",
        CommandState::NoResult => " (no result)",
    };
    let parallel = if command.overlaps {
        " (in parallel)"
    } else {
        ""
    };
    format!("{duration}  {}{state}{parallel}", command.label)
}

fn progress_line(progress: &ProgressCount) -> String {
    format!(
        "progress: {}/{} (provisional; the verdict is the step's output)",
        progress.done, progress.total
    )
}

/// What a running agent step is doing as of `now`, one fact per line, each line starting
/// with `indent`. `None` for any other step, and when the log has nothing to show or
/// can't be read: this only decorates a run's detail, so it never fails.
pub fn running_step_progress(
    conn: &Connection,
    step: &WorkflowRunStep,
    now: DateTime<Utc>,
    indent: &str,
) -> Option<String> {
    if step.status != WorkflowStepStatus::Running
        || step.role == runkon_flow::constants::STEP_ROLE_SCRIPT
        || is_workflow_call_step(step)
    {
        return None;
    }
    let child_run_id = step.child_run_id.as_deref()?;
    let (facts, timeline) = match load_agent_timeline(conn, child_run_id, now) {
        Ok(loaded) => loaded?,
        Err(e) => {
            tracing::warn!(
                step = %step.step_name,
                agent_run = child_run_id,
                error = %e,
                "could not read the progress of a running step"
            );
            return None;
        }
    };
    if timeline.started_at.is_none() && timeline.sections.is_empty() {
        return None;
    }
    let lines = progress_lines(&timeline, facts.waiting, now);
    Some(lines.iter().map(|l| format!("{indent}{l}\n")).collect())
}

/// The run's facts and timeline for [`running_step_progress`]. `None` when there is no
/// such agent run.
///
/// Each poll of a running step re-reads the whole log. This is deliberate, with no cache:
/// see [`load_timeline`].
fn load_agent_timeline(
    conn: &Connection,
    agent_run_id: &str,
    now: DateTime<Utc>,
) -> Result<Option<(TimelineRunFacts, StepTimeline)>> {
    let Some(run) = AgentManager::new(conn).get_run(agent_run_id)? else {
        return Ok(None);
    };
    Ok(Some((
        TimelineRunFacts::from(&run),
        load_timeline(&run, now)?,
    )))
}

fn progress_lines(timeline: &StepTimeline, waiting: bool, now: DateTime<Utc>) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(match &timeline.current {
        _ if waiting => "now: waiting for feedback".to_string(),
        Some(current) => {
            let running = current
                .running_ms
                .map(|ms| format!(" (running for {})", fmt_ms(ms)))
                .unwrap_or_default();
            let others = match current.others {
                0 => String::new(),
                n => format!(" + {n} more in parallel"),
            };
            format!("now: {}{running}{others}", current.label)
        }
        None => "now: model is working".to_string(),
    });
    if let Some(update) = &timeline.latest_update {
        let age = timeline
            .latest_update_at
            .as_deref()
            .and_then(parse_time)
            .map(|at| {
                let ms = (now - at).num_milliseconds().max(0);
                format!(" ({} ago)", fmt_ms(ms))
            })
            .unwrap_or_default();
        lines.push(format!("latest update{age}: {update}"));
    }
    if timeline.started_at.is_some() {
        let share = timeline
            .commands_pct
            .map(|pct| format!(" · {pct}% in commands"))
            .unwrap_or_default();
        lines.push(format!("elapsed: {}{share}", fmt_ms(timeline.total_ms)));
    }
    if let Some(progress) = &timeline.progress {
        lines.push(progress_line(progress));
    }
    lines.push("timeline: conductor_get_step_log mode=timeline".to_string());
    lines
}

/// `1h02m05s`, `17m45s`, `42s`, or `0.4s` below one second.
pub(super) fn fmt_ms(ms: i64) -> String {
    if ms > 0 && ms < 1000 {
        return format!("{:.1}s", ms as f64 / 1000.0);
    }
    let secs = ms / 1000;
    let (h, m, s) = (secs / 3600, secs % 3600 / 60, secs % 60);
    if h > 0 {
        format!("{h}h{m:02}m{s:02}s")
    } else if m > 0 {
        format!("{m}m{s:02}s")
    } else {
        format!("{s}s")
    }
}

/// Elapsed time as a clock: `2:45`, `1:02:05`.
fn fmt_offset(ms: i64) -> String {
    let secs = ms / 1000;
    let (h, m, s) = (secs / 3600, secs % 3600 / 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Render a script step's log. `log_path` is the step row's `output_file`.
///
/// runkon records the path before the script starts but creates the file on its first
/// output, and clears the path of a step that ended without any. So when the file isn't
/// found, the row is read again: the step may still be running, or have ended since.
fn render_script_log(
    target: &StepLogTarget,
    log_path: Option<&Path>,
    mode: StepLogMode,
    reread_step: impl FnOnce(&str) -> Result<Option<WorkflowRunStep>>,
) -> Result<String> {
    let step = &target.step;
    if matches!(mode, StepLogMode::Prompt) {
        return Err(ConductorError::Workflow(format!(
            "Step '{}' is a script step and has no prompt",
            step.step_name
        )));
    }
    if matches!(mode, StepLogMode::Timeline) {
        return Err(ConductorError::Workflow(format!(
            "Step '{}' is a script step and has no timeline",
            step.step_name
        )));
    }
    let failed = match render_script_step(step, log_path, mode) {
        Ok(out) => return Ok(out),
        Err(failed) => failed,
    };
    if failed.error.kind() != ErrorKind::NotFound {
        return Err(script_log_error(target, failed));
    }
    let Some(fresh) = reread_step(&step.id)? else {
        return Err(script_log_error(target, failed));
    };
    if !fresh.status.is_terminal() {
        return Ok(format!(
            "{}Script step '{}' has no log yet: it is still running.\n",
            script_head(&fresh),
            fresh.step_name
        ));
    }
    let fresh_path = fresh.output_file.as_deref().map(Path::new);
    render_script_step(&fresh, fresh_path, mode).map_err(|failed| script_log_error(target, failed))
}

/// A script log that couldn't be read.
struct ScriptLogReadError<'a> {
    path: &'a Path,
    error: std::io::Error,
}

/// The error for a script log that couldn't be read: [`ConductorError::ScriptLogGone`] when the
/// file doesn't exist.
fn script_log_error(target: &StepLogTarget, failed: ScriptLogReadError<'_>) -> ConductorError {
    let ScriptLogReadError { path, error } = failed;
    let message = format!(
        "Log file not found for script step '{}' of run {} at '{}': {error}",
        target.step.step_name,
        target.run_id,
        path.display()
    );
    if error.kind() == ErrorKind::NotFound {
        ConductorError::ScriptLogGone(message)
    } else {
        ConductorError::Workflow(message)
    }
}

/// The lines that open a script step's answer.
fn script_head(step: &WorkflowRunStep) -> String {
    let mut head = format!(
        "step: {} (iteration {}, attempt {})\nstatus: {}\n",
        step.step_name,
        step.iteration,
        step.retry_count + 1,
        step.status
    );
    if let Some(err) = step.step_error.as_deref() {
        head.push_str(&format!("step error: {err}\n"));
    }
    head
}

/// Render `step` with the log at `log_path`, or with a note when it has none.
fn render_script_step<'a>(
    step: &WorkflowRunStep,
    log_path: Option<&'a Path>,
    mode: StepLogMode,
) -> std::result::Result<String, ScriptLogReadError<'a>> {
    let head = script_head(step);
    let flow_output = flow_output_section(step);
    let Some(path) = log_path else {
        let mut out = format!(
            "{head}Script step '{}' left no log: it wrote nothing to stderr or outside FLOW_OUTPUT, or ran before runkon 0.10.\n",
            step.step_name
        );
        if let Some(section) = flow_output {
            out.push_str(&section);
        }
        return Ok(out);
    };
    let contents =
        std::fs::read_to_string(path).map_err(|error| ScriptLogReadError { path, error })?;
    let tail_section = flow_output.unwrap_or_default();
    Ok(match mode {
        // "Full" is the raw log file; callers may pipe it.
        StepLogMode::Full => contents,
        StepLogMode::Tail { lines } => format!(
            "{head}{}{tail_section}",
            render_tail_of(&contents, lines, "lines")
        ),
        StepLogMode::Prompt | StepLogMode::Timeline => {
            unreachable!("rejected by render_script_log")
        }
        // runkon caps the log at about 64 KiB, so the whole of it is the result.
        StepLogMode::Result => format!("{head}--- log ---\n{contents}{tail_section}"),
    })
}

/// The FLOW_OUTPUT the engine stored on a script step's row (`context_out`, `markers_out`),
/// rendered as a section. `None` when the step emitted neither context nor markers.
fn flow_output_section(step: &WorkflowRunStep) -> Option<String> {
    let context = step.context_out.as_deref().filter(|c| !c.is_empty());
    let raw_markers = step.markers_out.as_deref().map(str::trim);
    let markers: Option<String> = match raw_markers {
        None | Some("") => None,
        Some(raw) => match serde_json::from_str::<Vec<String>>(raw) {
            Ok(list) if list.is_empty() => None,
            Ok(list) => Some(list.join(", ")),
            Err(_) => Some(raw.to_string()),
        },
    };
    if context.is_none() && markers.is_none() {
        return None;
    }
    let mut out = format!(
        "--- FLOW_OUTPUT ---\nmarkers: {}\n",
        markers.as_deref().unwrap_or("(none)")
    );
    if let Some(c) = context {
        out.push_str("context:\n");
        out.push_str(c);
        if !c.ends_with('\n') {
            out.push('\n');
        }
    }
    Some(out)
}

fn header(target: &StepLogTarget, excerpt: Option<&str>) -> String {
    let step = &target.step;
    let child_run_id = match &target.source {
        StepLogSource::Agent { child_run_id, .. } => child_run_id.as_str(),
        StepLogSource::Script { .. } => "",
    };
    let mut out = format!(
        "step: {} (iteration {})\nstatus: {}\nagent run: {}\n",
        step.step_name, step.iteration, step.status, child_run_id
    );
    if let Some(err) = step.step_error.as_deref() {
        out.push_str(&format!("step error: {err}\n"));
    }
    if let Some(excerpt) = excerpt {
        out.push_str(excerpt);
        out.push('\n');
    }
    out
}

/// Last `n` non-empty lines, each cut to ~4 KB, the whole capped at ~100 KB by
/// dropping the oldest lines.
fn render_tail(contents: &str, n: usize) -> String {
    render_tail_of(contents, n, "messages")
}

/// [`render_tail`] with the noun for the line count ("messages" for agent logs, "lines" for text logs).
fn render_tail_of(contents: &str, n: usize, unit: &str) -> String {
    let lines: Vec<&str> = contents.lines().filter(|l| !l.trim().is_empty()).collect();
    let total = lines.len();
    let mut kept: Vec<String> = Vec::new();
    let mut bytes = 0;
    for line in lines.iter().rev().take(n) {
        let line = truncate_line(line);
        if bytes + line.len() + 1 > MAX_TAIL_BYTES && !kept.is_empty() {
            break;
        }
        bytes += line.len() + 1;
        kept.push(line);
    }
    kept.reverse();
    format!(
        "--- last {} of {total} {unit} ---\n{}\n",
        kept.len(),
        kept.join("\n")
    )
}

fn truncate_line(line: &str) -> String {
    truncate_utf8(line, MAX_LINE_BYTES)
}

/// Cut `s` to at most `max_bytes` on a character boundary, noting how many bytes were dropped.
pub(crate) fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… [truncated {} bytes]", &s[..end], s.len() - end)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`super::render_step_log`] for a step whose row hasn't changed since it was resolved.
    fn render_step_log(t: &StepLogTarget, mode: StepLogMode) -> Result<String> {
        super::render_step_log(t, mode, |_| Ok(Some(t.step.clone())))
    }

    fn target(log: &str, db_result: Option<&str>) -> (StepLogTarget, PathBuf) {
        let dir = crate::test_helpers::ensure_agent_log_dir();
        let nonce = ulid::Ulid::new();
        let path = dir.join(format!("test-step-log-{nonce}.log"));
        std::fs::write(&path, log).unwrap();
        let t = StepLogTarget {
            run_id: "r1".into(),
            step: sample_step(),
            source: StepLogSource::Agent {
                child_run_id: "c1".into(),
                log_path: path.clone(),
                agent_result_text: db_result.map(String::from),
                prompt: None,
                prompt_warnings: Vec::new(),
                run_facts: TimelineRunFacts::default(),
            },
            output_error: false,
        };
        (t, path)
    }

    fn sample_step() -> WorkflowRunStep {
        WorkflowRunStep {
            id: "s1".into(),
            workflow_run_id: "r1".into(),
            step_name: "plan".into(),
            child_run_id: Some("c1".into()),
            ..Default::default()
        }
    }

    #[test]
    fn mode_parse_defaults_and_clamps() {
        assert_eq!(StepLogMode::parse(None, None).unwrap(), StepLogMode::Result);
        assert_eq!(
            StepLogMode::parse(Some("tail"), None).unwrap(),
            StepLogMode::Tail { lines: 20 }
        );
        assert_eq!(
            StepLogMode::parse(Some("tail"), Some(0)).unwrap(),
            StepLogMode::Tail { lines: 1 }
        );
        assert_eq!(
            StepLogMode::parse(Some("tail"), Some(9999)).unwrap(),
            StepLogMode::Tail { lines: 200 }
        );
        assert_eq!(
            StepLogMode::parse(Some("full"), None).unwrap(),
            StepLogMode::Full
        );
        let err = StepLogMode::parse(Some("bogus"), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("result") && err.contains("tail") && err.contains("full"));
        assert!(err.contains("prompt"));
        assert_eq!(
            StepLogMode::parse(Some("prompt"), None).unwrap(),
            StepLogMode::Prompt
        );
        assert!(err.contains("timeline"));
        assert_eq!(
            StepLogMode::parse(Some("timeline"), None).unwrap(),
            StepLogMode::Timeline
        );
    }

    /// Ten seconds of model time, then a 301 s and a 0.5 s command started together, a
    /// failed one, and the output.
    const TIMELINE_LOG: &str = concat!(
        r#"{"type":"system","subtype":"init","uuid":"1","written_at":"2026-01-01T00:00:00Z"}"#,
        "\n",
        r#"{"type":"assistant","uuid":"2","timestamp":"2026-01-01T00:00:05Z","message":{"content":[{"type":"text","text":"Running the UI tests"}]}}"#,
        "\n",
        r#"{"type":"assistant","uuid":"3","timestamp":"2026-01-01T00:00:10Z","message":{"content":[{"type":"tool_use","id":"a","name":"Bash","input":{"description":"run tests"}}]}}"#,
        "\n",
        r#"{"type":"assistant","uuid":"4","timestamp":"2026-01-01T00:00:10Z","message":{"content":[{"type":"tool_use","id":"b","name":"Read","input":{"file_path":"/x.png"}}]}}"#,
        "\n",
        r#"{"type":"user","uuid":"5","timestamp":"2026-01-01T00:00:10.500Z","message":{"content":[{"type":"tool_result","tool_use_id":"b","content":"ok"}]}}"#,
        "\n",
        r#"{"type":"user","uuid":"6","timestamp":"2026-01-01T00:05:11Z","message":{"content":[{"type":"tool_result","tool_use_id":"a","content":"ok"}]}}"#,
        "\n",
        r#"{"type":"assistant","uuid":"7","timestamp":"2026-01-01T00:05:12Z","message":{"content":[{"type":"tool_use","id":"c","name":"Bash","input":{"description":"lint"}}]}}"#,
        "\n",
    );
    const PROGRESS_LOG_LINE: &str = concat!(
        r#"{"type":"assistant","uuid":"8","timestamp":"2026-01-01T00:05:12Z","message":{"content":[{"type":"text","text":"[PROGRESS] 1/2 Tests run: pass"}]}}"#,
        "\n",
    );
    const TIMELINE_END: &str = concat!(
        r#"{"type":"user","uuid":"9","timestamp":"2026-01-01T00:05:12.200Z","message":{"content":[{"type":"tool_result","tool_use_id":"c","is_error":true,"content":"no"}]}}"#,
        "\n",
        r#"{"type":"result","uuid":"10","written_at":"2026-01-01T00:05:20Z","result":"ok","num_turns":4,"total_cost_usd":3.281}"#,
        "\n",
    );

    #[test]
    fn timeline_mode_lists_sections_and_shares() {
        let (t, path) = target(
            &format!("{TIMELINE_LOG}{PROGRESS_LOG_LINE}{TIMELINE_END}"),
            None,
        );
        let out = render_step_log(&t, StepLogMode::Timeline).unwrap();
        assert!(out.contains("step: plan"), "{out}");
        assert!(
            out.contains("total 5m20s · commands 5m01s (94%) · model 18s · 4 turns · $3.28\n"),
            "{out}"
        );
        assert!(out.contains("progress: 1/2 (provisional"), "{out}");
        assert!(out.contains("  1. Tests run: pass\n"), "{out}");
        assert!(out.contains("0:05 (5m15s) Running the UI tests\n"), "{out}");
        assert!(
            out.contains("    5m01s  [Bash] run tests (in parallel)\n"),
            "{out}"
        );
        assert!(out.contains("    0.2s  [Bash] lint (failed)\n"), "{out}");
        assert!(out.contains("    + 1 more under 1s\n"), "{out}");
        assert!(!out.contains("x.png"), "{out}");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn timeline_mode_without_progress_lines_shows_no_count() {
        let (t, path) = target(&format!("{TIMELINE_LOG}{TIMELINE_END}"), None);
        let out = render_step_log(&t, StepLogMode::Timeline).unwrap();
        assert!(!out.contains("progress"), "{out}");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn timeline_mode_reports_an_empty_and_a_missing_log() {
        let (t, path) = target("", None);
        let out = render_step_log(&t, StepLogMode::Timeline).unwrap();
        assert!(out.contains("No text updates or commands yet"), "{out}");
        std::fs::remove_file(path).ok();
        let err = render_step_log(&t, StepLogMode::Timeline)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Log file not found"), "{err}");
    }

    #[test]
    fn timeline_mode_read_error_names_the_step_run_and_path() {
        let (mut t, path) = target("", None);
        std::fs::remove_file(&path).ok();
        // A directory opens but can't be read.
        let dir = tempfile::tempdir().unwrap();
        if let StepLogSource::Agent { log_path, .. } = &mut t.source {
            *log_path = dir.path().to_path_buf();
        }
        let err = render_step_log(&t, StepLogMode::Timeline)
            .unwrap_err()
            .to_string();
        let expected = format!(
            "Failed to read log for step 'plan' of run {} (agent run c1) at '{}': ",
            t.run_id,
            dir.path().display()
        );
        assert!(err.contains(&expected), "{err}");
    }

    #[test]
    fn timeline_mode_on_script_step_errors() {
        let t = StepLogTarget {
            run_id: "r1".into(),
            step: sample_step(),
            source: StepLogSource::Script { log_path: None },
            output_error: false,
        };
        let err = render_step_log(&t, StepLogMode::Timeline)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no timeline"), "{err}");
    }

    #[test]
    fn durations_are_short() {
        assert_eq!(fmt_ms(0), "0s");
        assert_eq!(fmt_ms(400), "0.4s");
        assert_eq!(fmt_ms(1_065_000), "17m45s");
        assert_eq!(fmt_ms(3_725_000), "1h02m05s");
        assert_eq!(fmt_offset(165_000), "2:45");
        assert_eq!(fmt_offset(3_725_000), "1:02:05");
    }

    #[test]
    fn prompt_mode_shows_stored_prompt_with_length() {
        let (mut t, path) = target("{}\n", None);
        if let StepLogSource::Agent {
            prompt,
            prompt_warnings,
            ..
        } = &mut t.source
        {
            *prompt = Some("héllo\nworld".into());
            prompt_warnings.push(format!("{PROMPT_WARNING_PREFIX} agent a: lines 1-2"));
        }
        let out = render_step_log(&t, StepLogMode::Prompt).unwrap();
        assert!(out.contains("prompt (11 chars, 2 lines"), "{out}");
        assert!(out.contains("héllo\nworld"), "{out}");
        assert!(out.contains("Prompt warning: agent a"), "{out}");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn prompt_mode_without_stored_prompt() {
        let (t, path) = target("{}\n", None);
        let out = render_step_log(&t, StepLogMode::Prompt).unwrap();
        assert!(out.contains("No stored prompt"), "{out}");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn prompt_mode_on_script_step_errors() {
        let t = StepLogTarget {
            run_id: "r1".into(),
            step: sample_step(),
            source: StepLogSource::Script { log_path: None },
            output_error: false,
        };
        let err = render_step_log(&t, StepLogMode::Prompt)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no prompt"), "{err}");
    }

    #[test]
    fn result_mode_uses_last_result_event() {
        let log = "{\"type\":\"assistant\"}\n{\"type\":\"result\",\"result\":\"first\"}\n{\"type\":\"result\",\"result\":\"final answer\"}\n";
        let (t, path) = target(log, Some("db text"));
        let out = render_step_log(&t, StepLogMode::Result).unwrap();
        assert!(out.contains("final answer"), "{out}");
        assert!(!out.contains("first"), "{out}");
        assert!(out.contains("agent run: c1"), "{out}");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn result_mode_falls_back_to_db_text() {
        let (t, path) = target("{\"type\":\"assistant\"}\n", Some("db text"));
        let out = render_step_log(&t, StepLogMode::Result).unwrap();
        assert!(out.contains("db text"), "{out}");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn result_mode_falls_back_to_tail() {
        let (t, path) = target("{\"type\":\"assistant\",\"n\":1}\n", None);
        let out = render_step_log(&t, StepLogMode::Result).unwrap();
        assert!(out.contains("No result message yet"), "{out}");
        assert!(out.contains("\"n\":1"), "{out}");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn tail_returns_last_n_lines() {
        let log: String = (0..10).map(|i| format!("{{\"i\":{i}}}\n")).collect();
        let (t, path) = target(&log, None);
        let out = render_step_log(&t, StepLogMode::Tail { lines: 3 }).unwrap();
        assert!(out.contains("last 3 of 10 messages"), "{out}");
        assert!(
            out.contains("{\"i\":9}") && out.contains("{\"i\":7}"),
            "{out}"
        );
        assert!(!out.contains("{\"i\":6}"), "{out}");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn tail_truncates_long_lines_and_caps_total() {
        let long = "é".repeat(5000);
        assert!(truncate_line(&long).contains("[truncated"));
        let big = format!("{}\n", "x".repeat(MAX_LINE_BYTES));
        let log = big.repeat(60);
        let out = render_tail(&log, 60);
        assert!(out.len() < MAX_TAIL_BYTES + 1024, "len {}", out.len());
        assert!(out.contains("of 60 messages"));
    }

    #[test]
    fn full_mode_reads_whole_file_and_reports_missing() {
        let (mut t, path) = target("line1\nline2\n", None);
        assert_eq!(
            render_step_log(&t, StepLogMode::Full).unwrap(),
            "line1\nline2\n"
        );
        std::fs::remove_file(&path).ok();
        t.source = StepLogSource::Agent {
            child_run_id: "c1".into(),
            log_path: path,
            agent_result_text: None,
            prompt: None,
            prompt_warnings: Vec::new(),
            run_facts: TimelineRunFacts::default(),
        };
        let err = render_step_log(&t, StepLogMode::Full)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Log file not found") && err.contains("plan"),
            "{err}"
        );
    }

    // --- resolve_step_log_target ---

    use crate::test_helpers::{seed_step_with_agent_run, setup_db_with_agent_run};
    use crate::workflow::{create_workflow_run, insert_step, WorkflowStepStatus};

    fn db_with_run() -> (Connection, String) {
        let conn = setup_db_with_agent_run();
        let run = create_workflow_run(&conn, "wf", None, "ar1", false, "manual", None).unwrap();
        (conn, run.id.clone())
    }

    #[test]
    fn resolve_prompt_mode_reads_prompt_and_only_warnings() {
        let (conn, run_id) = db_with_run();
        let seeded = seed_step_with_agent_run(
            &conn,
            &run_id,
            "plan",
            0,
            WorkflowStepStatus::Completed,
            None,
            None,
            "",
        );
        let mgr = AgentManager::new(&conn);
        let warning = format!("{PROMPT_WARNING_PREFIX} agent a: lines 1-2");
        for (kind, summary) in [
            (crate::agent::types::EVENT_KIND_SYSTEM, warning.as_str()),
            (crate::agent::types::EVENT_KIND_PROMPT, "first prompt"),
            (crate::agent::types::EVENT_KIND_SYSTEM, "unrelated"),
            (crate::agent::types::EVENT_KIND_PROMPT, "second prompt"),
        ] {
            mgr.create_event(
                &seeded.child_run_id,
                kind,
                summary,
                "2026-01-01T00:00:00Z",
                None,
            )
            .unwrap();
        }
        let t = resolve_step_log_target(&conn, &run_id, "plan", StepLogMode::Prompt).unwrap();
        let StepLogSource::Agent {
            prompt,
            prompt_warnings,
            ..
        } = &t.source
        else {
            panic!("expected an agent source");
        };
        assert_eq!(prompt.as_deref(), Some("first prompt"));
        assert_eq!(prompt_warnings, &vec![warning]);

        // Other modes skip the event read.
        let t = resolve_step_log_target(&conn, &run_id, "plan", StepLogMode::Result).unwrap();
        let StepLogSource::Agent {
            prompt,
            prompt_warnings,
            ..
        } = &t.source
        else {
            panic!("expected an agent source");
        };
        assert!(prompt.is_none() && prompt_warnings.is_empty());
        std::fs::remove_file(seeded.log_path).ok();
    }

    #[test]
    fn resolve_prompt_mode_without_events_is_empty() {
        let (conn, run_id) = db_with_run();
        let seeded = seed_step_with_agent_run(
            &conn,
            &run_id,
            "plan",
            0,
            WorkflowStepStatus::Completed,
            None,
            None,
            "",
        );
        let t = resolve_step_log_target(&conn, &run_id, "plan", StepLogMode::Prompt).unwrap();
        let StepLogSource::Agent {
            prompt,
            prompt_warnings,
            ..
        } = &t.source
        else {
            panic!("expected an agent source");
        };
        assert!(prompt.is_none() && prompt_warnings.is_empty());
        std::fs::remove_file(seeded.log_path).ok();
    }

    fn progress_of(log: &str, status: WorkflowStepStatus) -> Option<String> {
        progress_after(log, status, |_, _| {})
    }

    /// [`progress_of`] with a change to the seeded agent run before the progress is read.
    fn progress_after(
        log: &str,
        status: WorkflowStepStatus,
        change: impl FnOnce(&Connection, &str),
    ) -> Option<String> {
        let (conn, run_id) = db_with_run();
        let seeded = seed_step_with_agent_run(&conn, &run_id, "plan", 0, status, None, None, log);
        change(&conn, &seeded.child_run_id);
        let step = crate::workflow::get_workflow_steps(&conn, &run_id)
            .unwrap()
            .remove(0);
        let now = parse_time("2026-01-01T00:06:12Z").unwrap();
        let out = running_step_progress(&conn, &step, now, "    ");
        std::fs::remove_file(seeded.log_path).ok();
        out
    }

    #[test]
    fn running_step_shows_command_update_and_count() {
        let log = format!("{TIMELINE_LOG}{PROGRESS_LOG_LINE}");
        let out = progress_of(&log, WorkflowStepStatus::Running).unwrap();
        assert_eq!(
            out,
            "    now: [Bash] lint (running for 1m00s)\n\
             \x20   latest update (6m07s ago): Running the UI tests\n\
             \x20   elapsed: 6m12s · 97% in commands\n\
             \x20   progress: 1/2 (provisional; the verdict is the step's output)\n\
             \x20   timeline: conductor_get_step_log mode=timeline\n"
        );
    }

    #[test]
    fn running_step_waiting_for_a_person_hides_the_open_command() {
        let log = format!("{TIMELINE_LOG}{PROGRESS_LOG_LINE}");
        let asked = progress_after(&log, WorkflowStepStatus::Running, |conn, id| {
            crate::test_helpers::insert_pending_request(
                conn,
                id,
                "Proceed?",
                "2026-12-16T10:00:00Z",
            );
        });
        let idle = progress_after(&log, WorkflowStepStatus::Running, |conn, id| {
            conn.execute(
                "UPDATE agent_runs SET status = ?1 WHERE id = ?2",
                rusqlite::params![crate::agent::AgentRunStatus::Idle, id],
            )
            .unwrap();
        });
        for out in [asked, idle] {
            let out = out.unwrap();
            assert!(out.contains("now: waiting for feedback\n"), "{out}");
            assert!(!out.contains("[Bash] lint"), "{out}");
        }
    }

    #[test]
    fn running_step_without_progress_lines_shows_no_count() {
        let out = progress_of(TIMELINE_LOG, WorkflowStepStatus::Running).unwrap();
        assert!(!out.contains("progress"), "{out}");
    }

    #[test]
    fn only_running_steps_with_a_readable_log_show_progress() {
        assert_eq!(
            progress_of(TIMELINE_LOG, WorkflowStepStatus::Completed),
            None
        );
        assert_eq!(progress_of("", WorkflowStepStatus::Running), None);
        assert_eq!(progress_of("not json\n", WorkflowStepStatus::Running), None);

        let (conn, _) = db_with_run();
        let mut step = sample_step();
        step.status = WorkflowStepStatus::Running;
        let now = parse_time("2026-01-01T00:00:00Z").unwrap();
        // The agent run doesn't exist, then the step is a script.
        assert_eq!(running_step_progress(&conn, &step, now, ""), None);
        step.role = "script".into();
        assert_eq!(running_step_progress(&conn, &step, now, ""), None);
    }

    #[test]
    fn resolve_unknown_run_errors() {
        let (conn, _) = db_with_run();
        let err = resolve_step_log_target(&conn, "nope", "plan", StepLogMode::Result).unwrap_err();
        assert!(
            matches!(err, ConductorError::WorkflowRunNotFound { .. }),
            "{err}"
        );
    }

    #[test]
    fn resolve_unknown_step_errors() {
        let (conn, run_id) = db_with_run();
        let err = resolve_step_log_target(&conn, &run_id, "missing", StepLogMode::Result)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Step 'missing' not found"), "{err}");
    }

    #[test]
    fn resolve_step_without_agent_run_errors() {
        let (conn, run_id) = db_with_run();
        insert_step(&conn, &run_id, "gate", "actor", false, 0, 0).unwrap();
        let err = resolve_step_log_target(&conn, &run_id, "gate", StepLogMode::Result)
            .unwrap_err()
            .to_string();
        assert!(err.contains("has no agent run"), "{err}");
    }

    #[test]
    fn resolve_picks_highest_iteration() {
        let (conn, run_id) = db_with_run();
        let done = WorkflowStepStatus::Completed;
        // Seed the later iteration first so row order can't explain the result.
        let second =
            seed_step_with_agent_run(&conn, &run_id, "plan", 1, done.clone(), None, None, "");
        let first = seed_step_with_agent_run(&conn, &run_id, "plan", 0, done, None, None, "");
        let t = resolve_step_log_target(&conn, &run_id, "plan", StepLogMode::Result).unwrap();
        assert_eq!(t.step.iteration, 1);
        let StepLogSource::Agent {
            child_run_id,
            log_path,
            ..
        } = &t.source
        else {
            panic!("expected an agent source");
        };
        assert_eq!(child_run_id, &second.child_run_id);
        assert_eq!(log_path, &second.log_path);
        assert!(!t.output_error);
        std::fs::remove_file(first.log_path).ok();
        std::fs::remove_file(second.log_path).ok();
    }

    #[test]
    fn resolve_carries_stored_result_and_flags_output_error() {
        let (conn, run_id) = db_with_run();
        let seeded = seed_step_with_agent_run(
            &conn,
            &run_id,
            "plan",
            0,
            WorkflowStepStatus::Failed,
            Some("structured output validation: Invalid JSON in FLOW_OUTPUT: oops"),
            Some("<<<FLOW_OUTPUT>>>\n{bad\n<<<END_FLOW_OUTPUT>>>"),
            "{\"type\":\"assistant\"}\n",
        );
        let t = resolve_step_log_target(&conn, &run_id, "plan", StepLogMode::Result).unwrap();
        assert!(t.output_error);
        let out = render_step_log(&t, StepLogMode::Result).unwrap();
        assert!(
            out.contains("parsed FLOW_OUTPUT block (line 1 of result): {bad"),
            "{out}"
        );
        let out = render_step_log(&t, StepLogMode::Tail { lines: 5 }).unwrap();
        assert!(out.contains("parsed FLOW_OUTPUT block"), "{out}");
        std::fs::remove_file(seeded.log_path).ok();
    }

    // --- script steps ---

    fn seed_script_step(
        conn: &Connection,
        run_id: &str,
        name: &str,
        retry_count: i64,
        output_file: Option<&std::path::Path>,
    ) {
        let id = crate::workflow::insert_step_running(
            conn,
            run_id,
            name,
            "script",
            false,
            0,
            0,
            retry_count,
        )
        .unwrap();
        conn.execute(
            "UPDATE workflow_run_steps SET output_file = ?1, status = 'failed' WHERE id = ?2",
            rusqlite::params![output_file.map(|p| p.to_string_lossy().into_owned()), id],
        )
        .unwrap();
    }

    fn script_log_file(contents: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("test-script-log-{}.log", ulid::Ulid::new()));
        std::fs::write(&path, contents).unwrap();
        path
    }

    #[test]
    fn script_step_renders_log_in_every_mode() {
        let (conn, run_id) = db_with_run();
        let log = script_log_file("--- stderr ---\nwarn one\nboom\n");
        seed_script_step(&conn, &run_id, "build", 0, Some(&log));
        let t = resolve_step_log_target(&conn, &run_id, "build", StepLogMode::Result).unwrap();
        assert!(matches!(t.source, StepLogSource::Script { .. }));

        let out = render_step_log(&t, StepLogMode::Result).unwrap();
        assert!(out.contains("warn one") && out.contains("boom"), "{out}");
        assert!(out.contains("step: build"), "{out}");

        let out = render_step_log(&t, StepLogMode::Tail { lines: 1 }).unwrap();
        assert!(out.contains("boom") && !out.contains("warn one"), "{out}");

        let out = render_step_log(&t, StepLogMode::Full).unwrap();
        assert_eq!(out, "--- stderr ---\nwarn one\nboom\n");
        std::fs::remove_file(log).ok();
    }

    #[test]
    fn script_step_without_output_file_says_no_log() {
        let (conn, run_id) = db_with_run();
        seed_script_step(&conn, &run_id, "quiet", 0, None);
        let t = resolve_step_log_target(&conn, &run_id, "quiet", StepLogMode::Result).unwrap();
        let out = render_step_log(&t, StepLogMode::Result).unwrap();
        assert!(out.contains("left no log"), "{out}");
    }

    fn set_flow_output(conn: &Connection, run_id: &str, ctx: Option<&str>, markers: Option<&str>) {
        conn.execute(
            "UPDATE workflow_run_steps SET context_out = ?1, markers_out = ?2 \
             WHERE workflow_run_id = ?3",
            rusqlite::params![ctx, markers, run_id],
        )
        .unwrap();
    }

    #[test]
    fn script_step_no_log_shows_flow_output() {
        let (conn, run_id) = db_with_run();
        seed_script_step(&conn, &run_id, "decide", 0, None);
        set_flow_output(
            &conn,
            &run_id,
            Some("Decisions:\n1. Q\n   Default: D"),
            Some(r#"["needs_decision","x"]"#),
        );
        let t = resolve_step_log_target(&conn, &run_id, "decide", StepLogMode::Result).unwrap();
        for mode in [
            StepLogMode::Result,
            StepLogMode::Tail { lines: 5 },
            StepLogMode::Full,
        ] {
            let out = render_step_log(&t, mode).unwrap();
            assert!(out.contains("left no log"), "{out}");
            assert!(out.contains("--- FLOW_OUTPUT ---"), "{out}");
            assert!(out.contains("markers: needs_decision, x"), "{out}");
            assert!(out.contains("1. Q\n   Default: D"), "{out}");
        }
    }

    #[test]
    fn script_step_no_log_no_flow_output_has_no_section() {
        let (conn, run_id) = db_with_run();
        seed_script_step(&conn, &run_id, "quiet", 0, None);
        set_flow_output(&conn, &run_id, Some(""), Some("[]"));
        let t = resolve_step_log_target(&conn, &run_id, "quiet", StepLogMode::Result).unwrap();
        let out = render_step_log(&t, StepLogMode::Result).unwrap();
        assert!(!out.contains("--- FLOW_OUTPUT ---"), "{out}");
    }

    #[test]
    fn script_step_log_then_flow_output_but_full_stays_raw() {
        let (conn, run_id) = db_with_run();
        let log = script_log_file("stderr line\n");
        seed_script_step(&conn, &run_id, "build", 0, Some(&log));
        set_flow_output(&conn, &run_id, Some("the context"), Some("[]"));
        let t = resolve_step_log_target(&conn, &run_id, "build", StepLogMode::Result).unwrap();

        let out = render_step_log(&t, StepLogMode::Result).unwrap();
        let log_at = out.find("stderr line").unwrap();
        let section_at = out.find("--- FLOW_OUTPUT ---").unwrap();
        assert!(log_at < section_at, "{out}");
        assert!(out.contains("markers: (none)"), "{out}");
        assert!(out.contains("the context"), "{out}");

        let out = render_step_log(&t, StepLogMode::Tail { lines: 5 }).unwrap();
        assert!(out.contains("the context"), "{out}");

        let out = render_step_log(&t, StepLogMode::Full).unwrap();
        assert_eq!(out, "stderr line\n");
        std::fs::remove_file(log).ok();
    }

    #[test]
    fn script_step_malformed_markers_shown_raw() {
        let (conn, run_id) = db_with_run();
        seed_script_step(&conn, &run_id, "odd", 0, None);
        set_flow_output(&conn, &run_id, None, Some("not-json"));
        let t = resolve_step_log_target(&conn, &run_id, "odd", StepLogMode::Result).unwrap();
        let out = render_step_log(&t, StepLogMode::Result).unwrap();
        assert!(out.contains("markers: not-json"), "{out}");
    }

    #[test]
    fn script_step_with_missing_file_reports_path() {
        let (conn, run_id) = db_with_run();
        let gone = std::env::temp_dir().join("test-script-log-gone-xyz.log");
        seed_script_step(&conn, &run_id, "build", 0, Some(&gone));
        let t = resolve_step_log_target(&conn, &run_id, "build", StepLogMode::Result).unwrap();
        let err = render_step_log(&t, StepLogMode::Result)
            .unwrap_err()
            .to_string();
        assert!(err.contains("test-script-log-gone-xyz.log"), "{err}");
    }

    const SCRIPT_LOG_MODES: [StepLogMode; 3] = [
        StepLogMode::Full,
        StepLogMode::Tail { lines: 5 },
        StepLogMode::Result,
    ];

    /// Seed a running script step whose log path is recorded, and resolve it. Nothing is
    /// created at `log`.
    fn running_script_target(conn: &Connection, run_id: &str, log: &Path) -> StepLogTarget {
        let id =
            crate::workflow::insert_step_running(conn, run_id, "verify", "script", false, 0, 0, 0)
                .unwrap();
        crate::workflow::set_step_output_file(conn, &id, &log.to_string_lossy()).unwrap();
        resolve_step_log_target(conn, run_id, "verify", StepLogMode::Full).unwrap()
    }

    fn end_script_step(conn: &Connection, t: &StepLogTarget, output_file: Option<&Path>) {
        conn.execute(
            "UPDATE workflow_run_steps SET status = 'completed', output_file = ?1 WHERE id = ?2",
            rusqlite::params![
                output_file.map(|p| p.to_string_lossy().into_owned()),
                t.step.id
            ],
        )
        .unwrap();
    }

    /// Render with the row read again from `conn`, as the callers do.
    fn render_rereading(conn: &Connection, t: &StepLogTarget, mode: StepLogMode) -> Result<String> {
        super::render_step_log(t, mode, |id| crate::workflow::get_step_by_id(conn, id))
    }

    #[test]
    fn running_script_step_without_a_file_has_no_log_yet() {
        let (conn, run_id) = db_with_run();
        let dir = tempfile::tempdir().unwrap();
        let t = running_script_target(&conn, &run_id, &dir.path().join("verify.log"));
        for mode in SCRIPT_LOG_MODES {
            let out = render_rereading(&conn, &t, mode).unwrap();
            assert_eq!(
                out,
                "step: verify (iteration 0, attempt 1)\nstatus: running\n\
                 Script step 'verify' has no log yet: it is still running.\n",
                "{mode:?}"
            );
        }
    }

    #[test]
    fn ended_script_step_without_its_file_is_gone() {
        let (conn, run_id) = db_with_run();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("verify.log");
        let running = running_script_target(&conn, &run_id, &log);
        end_script_step(&conn, &running, Some(&log));
        let ended = resolve_step_log_target(&conn, &run_id, "verify", StepLogMode::Full).unwrap();
        // `running` was resolved before the step ended, so only the second read shows it.
        for t in [&ended, &running] {
            for mode in SCRIPT_LOG_MODES {
                let err = render_rereading(&conn, t, mode).unwrap_err();
                assert!(matches!(err, ConductorError::ScriptLogGone(_)), "{err:?}");
                let err = err.to_string();
                assert!(
                    err.starts_with("workflow error: Log file not found for script step 'verify'"),
                    "{err}"
                );
                assert!(err.contains(&*log.to_string_lossy()), "{err}");
            }
        }
    }

    #[test]
    fn script_step_that_ends_between_the_reads_shows_how_it_ended() {
        let (conn, run_id) = db_with_run();
        let dir = tempfile::tempdir().unwrap();
        let t = running_script_target(&conn, &run_id, &dir.path().join("verify.log"));

        end_script_step(&conn, &t, None);
        for mode in SCRIPT_LOG_MODES {
            let out = render_rereading(&conn, &t, mode).unwrap();
            assert!(out.contains("status: completed"), "{out}");
            assert!(out.contains("left no log"), "{out}");
            assert!(!out.contains("still running"), "{out}");
        }

        let written = dir.path().join("written.log");
        std::fs::write(&written, "late line\n").unwrap();
        end_script_step(&conn, &t, Some(&written));
        for mode in SCRIPT_LOG_MODES {
            let out = render_rereading(&conn, &t, mode).unwrap();
            assert!(out.contains("late line"), "{out}");
            assert!(!out.contains("running"), "{out}");
        }
    }

    #[test]
    fn script_step_deleted_between_the_reads_is_gone() {
        let (conn, run_id) = db_with_run();
        let dir = tempfile::tempdir().unwrap();
        let t = running_script_target(&conn, &run_id, &dir.path().join("verify.log"));
        let err = super::render_step_log(&t, StepLogMode::Full, |_| Ok(None)).unwrap_err();
        assert!(matches!(err, ConductorError::ScriptLogGone(_)), "{err:?}");
    }

    #[test]
    fn other_script_log_read_errors_do_not_reread_the_step() {
        let (conn, run_id) = db_with_run();
        let dir = tempfile::tempdir().unwrap();
        // A directory exists but can't be read as a file.
        let t = running_script_target(&conn, &run_id, dir.path());
        for mode in SCRIPT_LOG_MODES {
            let err =
                super::render_step_log(&t, mode, |_| panic!("read the step again")).unwrap_err();
            assert!(matches!(err, ConductorError::Workflow(_)), "{err:?}");
        }
    }

    #[test]
    fn script_step_latest_attempt_wins() {
        let (conn, run_id) = db_with_run();
        let first = script_log_file("first attempt\n");
        let second = script_log_file("second attempt\n");
        // Seed the later attempt first so row order can't explain the result.
        seed_script_step(&conn, &run_id, "build", 1, Some(&second));
        seed_script_step(&conn, &run_id, "build", 0, Some(&first));
        let t = resolve_step_log_target(&conn, &run_id, "build", StepLogMode::Result).unwrap();
        let out = render_step_log(&t, StepLogMode::Full).unwrap();
        assert!(out.contains("second attempt"), "{out}");
        std::fs::remove_file(first).ok();
        std::fs::remove_file(second).ok();
    }
}
