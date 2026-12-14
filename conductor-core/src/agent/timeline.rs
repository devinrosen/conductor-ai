//! Where an agent step's time goes, computed from the agent's raw stream-json log.
//!
//! Each tool call is paired with its own result, so a call's duration is right even when
//! an agent makes several calls in one turn. The agent's top-level text updates head the
//! sections of the timeline, and `[PROGRESS] n/m <label>: <status>` lines give a
//! provisional count. An agent echoes such a line at the start of a command: a command is
//! logged as it was sent, while a text can be logged as reworded thinking.
//!
//! Most logs end in a repeated copy of their own last bytes, also while the agent runs,
//! and new lines appear before that copy. So the scanner ignores lines it has already
//! seen and never resumes from the end of the file.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::log_parsing::{parse_result_event, redact_secrets, tool_summary};
use super::status::AgentRunStatus;
use super::types::AgentRun;
use crate::error::Result;

/// Longest a heading, command label or progress label may be, in characters.
const MAX_LABEL_CHARS: usize = 160;
const PROGRESS_MARKER: &str = "[PROGRESS]";
const FLOW_OUTPUT_MARKER: &str = "<<<FLOW_OUTPUT>>>";
/// Heading for a text block that is only the step's output.
const FINAL_OUTPUT_HEADING: &str = "Final output";
/// Most logs a [`TimelineCache`] keeps a scanner for.
const MAX_CACHED_TIMELINES: usize = 16;

/// An agent step's time, split into the agent's own text updates and its commands.
/// "Command" means any tool call.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StepTimeline {
    /// False when the log file does not exist, as opposed to holding nothing yet.
    pub log_found: bool,
    /// First timestamp in the log; `None` when no line carries one.
    pub started_at: Option<String>,
    /// First to last timestamp, or to now while the run is active.
    pub total_ms: i64,
    /// Time during which at least one command ran. Overlapping calls count once.
    pub commands_ms: i64,
    /// What is left of the total after commands and idle time.
    pub model_ms: i64,
    /// Time between two sessions of the run, or spent waiting for feedback.
    pub idle_ms: i64,
    /// Share of the working time (total minus idle) spent in commands, 0 to 100.
    /// `None` when there is no working time to divide by.
    pub commands_pct: Option<i64>,
    pub turns: Option<i64>,
    pub cost_usd: Option<f64>,
    pub sections: Vec<TimelineSection>,
    /// The command running now; `None` while the model works or after the run ended.
    pub current: Option<CurrentCommand>,
    /// Heading of the agent's latest text update.
    pub latest_update: Option<String>,
    pub latest_update_at: Option<String>,
    /// `None` when the agent wrote no `[PROGRESS]` line.
    pub progress: Option<ProgressCount>,
}

/// The work that followed one text update.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimelineSection {
    /// `None` for work done before the agent's first text.
    pub heading: Option<String>,
    pub started_at: Option<String>,
    /// Time from the start of the timeline to the start of this section.
    pub offset_ms: Option<i64>,
    /// Time until the next section, or the end of the timeline.
    pub duration_ms: Option<i64>,
    /// Time during which at least one of the section's commands ran.
    pub commands_ms: i64,
    pub commands: Vec<TimelineCommand>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandState {
    Running,
    Done,
    Failed,
    /// The session ended before the call returned.
    NoResult,
}

/// One tool call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimelineCommand {
    pub tool_use_id: String,
    pub label: String,
    pub started_at: Option<String>,
    /// From the call to its own result, or to now while it runs. `None` when the log
    /// lacks either time.
    pub duration_ms: Option<i64>,
    pub state: CommandState,
    /// Another call was in flight at the same time. Calls of one turn may wait for each
    /// other, which the log doesn't show, so this duration can include a wait.
    pub overlaps: bool,
}

/// The earliest-started call still open, and how many others are open with it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CurrentCommand {
    pub label: String,
    pub started_at: Option<String>,
    pub running_ms: Option<i64>,
    pub others: usize,
}

/// The count from the agent's latest `[PROGRESS]` line. Always provisional: the verdict
/// is the step's output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProgressCount {
    pub done: u32,
    pub total: u32,
    pub items: Vec<ProgressItem>,
    pub provisional: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProgressItem {
    pub n: u32,
    pub label: String,
    pub status: String,
}

/// What the timeline needs from the `agent_runs` row.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TimelineRunFacts {
    /// The agent is working, so the timeline runs up to now.
    pub running: bool,
    /// The run is active but waits for a person.
    pub waiting: bool,
    pub ended_at: Option<DateTime<Utc>>,
    pub turns: Option<i64>,
    pub cost_usd: Option<f64>,
}

impl From<&AgentRun> for TimelineRunFacts {
    fn from(run: &AgentRun) -> Self {
        Self {
            running: run.status == AgentRunStatus::Running,
            waiting: matches!(
                run.status,
                AgentRunStatus::WaitingForFeedback | AgentRunStatus::Idle
            ),
            ended_at: run.ended_at.as_deref().and_then(parse_time),
            turns: run.num_turns,
            cost_usd: run.cost_usd,
        }
    }
}

/// Build the timeline of `run` as of `now`. A missing log gives `log_found: false`.
///
/// Every call reads and parses the whole log, including on MCP's running-step path, which
/// is polled. This is deliberate, with no cache: 95% of logs are under 0.5 MB, and the
/// largest measured (23 MB) parses in about 30 ms. A long-lived process that polls every
/// few seconds uses a [`TimelineCache`] instead.
pub fn load_timeline(run: &AgentRun, now: DateTime<Utc>) -> Result<StepTimeline> {
    load_timeline_at(&run.log_path()?, &TimelineRunFacts::from(run), now)
}

/// [`load_timeline`] for a caller that already resolved the log path and run facts.
pub(crate) fn load_timeline_at(
    path: &Path,
    facts: &TimelineRunFacts,
    now: DateTime<Utc>,
) -> Result<StepTimeline> {
    let mut scanner = TimelineScanner::default();
    scanner.read_new(path)?;
    Ok(scanner.finish(facts, now))
}

/// Timelines for a process that asks for the same running runs again and again. It keeps
/// the scanners of the most recently used logs, so a repeated [`load`](Self::load) reads
/// only the end of the log.
#[derive(Debug, Default)]
pub struct TimelineCache {
    scanners: Mutex<CachedScanners>,
}

#[derive(Debug, Default)]
struct CachedScanners {
    /// Keyed by log path, so a run whose `log_file` changes gets a new scanner.
    by_log: HashMap<PathBuf, CachedScanner>,
    /// Counts lookups, to order the entries by their last use.
    uses: u64,
}

#[derive(Debug)]
struct CachedScanner {
    last_used: u64,
    scanner: Arc<Mutex<TimelineScanner>>,
}

impl TimelineCache {
    /// The same timeline as [`load_timeline`]. A log is read under its own lock, so a slow
    /// read holds up only requests for the same log.
    pub fn load(&self, run: &AgentRun, now: DateTime<Utc>) -> Result<StepTimeline> {
        let path = run.log_path()?;
        let scanner = self.scanner(&path);
        let timeline = {
            let mut scanner = scanner.lock().unwrap_or_else(|poisoned| {
                // A panic may have left it half updated: read the log again from the start.
                scanner.clear_poison();
                let mut guard = poisoned.into_inner();
                *guard = TimelineScanner::default();
                guard
            });
            scanner.read_new(&path)?;
            scanner.finish(&TimelineRunFacts::from(run), now)
        };
        // The log of an ended run no longer grows, and a missing one has nothing to keep.
        if !run.is_active() || !timeline.log_found {
            self.with_scanners(|cached| cached.by_log.remove(&path));
        }
        Ok(timeline)
    }

    /// The scanner for the log at `path`. A new one evicts the least recently used.
    fn scanner(&self, path: &Path) -> Arc<Mutex<TimelineScanner>> {
        self.with_scanners(|cached| {
            cached.uses += 1;
            let last_used = cached.uses;
            if let Some(entry) = cached.by_log.get_mut(path) {
                entry.last_used = last_used;
                return entry.scanner.clone();
            }
            if cached.by_log.len() >= MAX_CACHED_TIMELINES {
                let oldest = cached
                    .by_log
                    .iter()
                    .min_by_key(|(_, entry)| entry.last_used)
                    .map(|(path, _)| path.clone());
                if let Some(oldest) = oldest {
                    cached.by_log.remove(&oldest);
                }
            }
            let scanner = Arc::<Mutex<TimelineScanner>>::default();
            cached.by_log.insert(
                path.to_path_buf(),
                CachedScanner {
                    last_used,
                    scanner: scanner.clone(),
                },
            );
            scanner
        })
    }

    fn with_scanners<T>(&self, f: impl FnOnce(&mut CachedScanners) -> T) -> T {
        f(&mut self.scanners.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

type Time = DateTime<Utc>;
type Interval = (Time, Time);

#[derive(Debug, Clone)]
struct Call {
    id: String,
    label: String,
    section: usize,
    started: Option<Time>,
    /// `Some` once the result arrived; its time may still be missing.
    result: Option<CallResult>,
    /// A new session started while the call was open, so no result will come.
    abandoned: bool,
    abandoned_at: Option<Time>,
}

#[derive(Debug, Clone, Copy)]
struct CallResult {
    at: Option<Time>,
    is_error: bool,
}

#[derive(Debug, Clone)]
struct SectionStart {
    heading: Option<String>,
    at: Option<Time>,
}

/// Accumulates a log line by line. Keep one between reads to parse only new lines.
#[derive(Debug, Clone, Default)]
pub struct TimelineScanner {
    log_found: bool,
    /// End of the last line that was new. Everything after it is read again next time.
    resume_offset: u64,
    /// Hashes of the `uuid`s seen, or of the whole line for a line without one.
    seen: HashSet<u64>,
    first_at: Option<Time>,
    last_at: Option<Time>,
    /// The latest session sent its `result` and nothing followed. The inner time is
    /// when that happened, if known.
    session_ended: Option<Option<Time>>,
    /// A new session started at an unknown time after this one; the next timestamp
    /// closes the gap.
    open_gap: Option<Time>,
    idle: Vec<Interval>,
    sections: Vec<SectionStart>,
    calls: Vec<Call>,
    call_index: HashMap<String, usize>,
    /// Heading and time of the latest text update.
    latest_update: Option<(String, Option<Time>)>,
    progress: Option<ProgressCount>,
    result_turns: Option<i64>,
    result_cost_usd: Option<f64>,
}

impl TimelineScanner {
    /// Read the complete lines added to the log at `path` since the last call. A log
    /// that shrank is read again from the start. A missing log is not an error.
    pub fn read_new(&mut self, path: &Path) -> std::io::Result<()> {
        let mut file = match std::fs::File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                *self = Self::default();
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        if file.metadata()?.len() < self.resume_offset {
            *self = Self::default();
        }
        self.log_found = true;
        file.seek(SeekFrom::Start(self.resume_offset))?;

        let mut reader = BufReader::new(file);
        let mut position = self.resume_offset;
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = reader.read_until(b'\n', &mut line)?;
            if read == 0 || line.last() != Some(&b'\n') {
                return Ok(());
            }
            position += read as u64;
            if self.feed(&line) {
                self.resume_offset = position;
            }
        }
    }

    /// Take in one line. Returns false for a line that can't be parsed or was seen before.
    fn feed(&mut self, line: &[u8]) -> bool {
        let line = line.trim_ascii();
        let Ok(event) = serde_json::from_slice::<Value>(line) else {
            return false;
        };
        let mut hasher = DefaultHasher::new();
        match event.get("uuid").and_then(Value::as_str) {
            Some(uuid) => uuid.hash(&mut hasher),
            None => line.hash(&mut hasher),
        }
        if !self.seen.insert(hasher.finish()) {
            return false;
        }

        let at = ["timestamp", "written_at"]
            .iter()
            .find_map(|key| parse_time(event.get(key)?.as_str()?));
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        // Before `last_at` moves on, so the gap starts at the previous session's end.
        if kind == "system" && event.get("subtype").and_then(Value::as_str) == Some("init") {
            self.start_session();
        }
        if let Some(at) = at {
            if let Some(from) = self.open_gap.take() {
                if at > from {
                    self.idle.push((from, at));
                }
            }
            self.first_at = Some(self.first_at.map_or(at, |t| t.min(at)));
            self.last_at = Some(self.last_at.map_or(at, |t| t.max(at)));
        }

        // The parent's own call already covers a subagent's time.
        let is_subagent = event
            .get("parent_tool_use_id")
            .is_some_and(|v| !v.is_null());
        match kind {
            "assistant" if !is_subagent => {
                self.session_ended = None;
                for block in content_blocks(&event) {
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(text) = block.get("text").and_then(Value::as_str) {
                                self.add_text(text, at);
                            }
                        }
                        Some("tool_use") => self.add_call(block, at),
                        _ => {}
                    }
                }
            }
            "user" if !is_subagent => {
                self.session_ended = None;
                for block in content_blocks(&event) {
                    if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                        self.add_result(block, at);
                    }
                }
            }
            "result" => {
                self.session_ended = Some(at.or(self.last_at));
                let result = parse_result_event(&event);
                self.result_turns = result.num_turns.or(self.result_turns);
                self.result_cost_usd = result.cost_usd.or(self.result_cost_usd);
            }
            _ => {}
        }
        true
    }

    /// An `init` event: a resumed session appends to the same log. The time since the
    /// previous session is idle, and calls that session left open never return.
    fn start_session(&mut self) {
        let ended = self.session_ended.take().flatten().or(self.last_at);
        for call in self.calls.iter_mut().filter(|c| c.result.is_none()) {
            if !call.abandoned {
                call.abandoned = true;
                call.abandoned_at = ended;
            }
        }
        // Keep an earlier open gap: it started first and nothing closed it.
        self.open_gap = self.open_gap.or(ended);
    }

    fn add_text(&mut self, text: &str, at: Option<Time>) {
        for line in text.lines() {
            if let Some((n, total, label, status)) = parse_progress_line(line) {
                self.add_progress(n, total, label, status);
            }
        }
        let Some(first) = text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !undecorated(l).starts_with(PROGRESS_MARKER))
        else {
            return;
        };
        let heading = if first.starts_with(FLOW_OUTPUT_MARKER) {
            FINAL_OUTPUT_HEADING.to_string()
        } else {
            clean(first)
        };
        self.latest_update = Some((heading.clone(), at));
        self.sections.push(SectionStart {
            heading: Some(heading),
            at,
        });
    }

    fn add_progress(&mut self, n: u32, total: u32, label: &str, status: &str) {
        let item = ProgressItem {
            n,
            label: clean(label),
            status: clean(status),
        };
        let progress = self.progress.get_or_insert_with(|| ProgressCount {
            done: n,
            total,
            items: Vec::new(),
            provisional: true,
        });
        progress.done = n;
        progress.total = total;
        // A line for a criterion reported before replaces it.
        match progress.items.iter_mut().find(|i| i.label == item.label) {
            Some(existing) => *existing = item,
            None => progress.items.push(item),
        }
    }

    fn add_call(&mut self, block: &Value, at: Option<Time>) {
        let Some(id) = block.get("id").and_then(Value::as_str) else {
            return;
        };
        if self.call_index.contains_key(id) {
            return;
        }
        if self.sections.is_empty() {
            self.sections.push(SectionStart {
                heading: None,
                at: self.first_at.or(at),
            });
        }
        let name = block
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        if name == "Bash" {
            let command = block.pointer("/input/command").and_then(Value::as_str);
            for line in command.unwrap_or("").lines() {
                if let Some((n, total, label, status)) =
                    echoed_text(line).and_then(parse_progress_line)
                {
                    self.add_progress(n, total, label, status);
                }
            }
        }
        self.call_index.insert(id.to_string(), self.calls.len());
        self.calls.push(Call {
            id: id.to_string(),
            label: clean(&tool_summary(name, block.get("input"))),
            section: self.sections.len() - 1,
            started: at,
            result: None,
            abandoned: false,
            abandoned_at: None,
        });
    }

    fn add_result(&mut self, block: &Value, at: Option<Time>) {
        let call = block
            .get("tool_use_id")
            .and_then(Value::as_str)
            .and_then(|id| self.call_index.get(id).copied())
            .and_then(|i| self.calls.get_mut(i))
            .filter(|c| c.result.is_none());
        if let Some(call) = call {
            call.result = Some(CallResult {
                at,
                is_error: block
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            });
        }
    }

    /// The timeline of everything read so far, as of `now`.
    pub fn finish(&self, facts: &TimelineRunFacts, now: DateTime<Utc>) -> StepTimeline {
        let active = facts.running || facts.waiting;
        // Where a call without a result ends, unless a later session replaced its own.
        let open_end = if active {
            Some(now)
        } else {
            facts.ended_at.or(self.last_at)
        };

        let mut intervals: Vec<Option<Interval>> = Vec::with_capacity(self.calls.len());
        let mut states = Vec::with_capacity(self.calls.len());
        for call in &self.calls {
            let (end, state) = match call.result {
                Some(r) if r.is_error => (r.at, CommandState::Failed),
                Some(r) => (r.at, CommandState::Done),
                None if call.abandoned => (call.abandoned_at, CommandState::NoResult),
                None if active => (open_end, CommandState::Running),
                None => (open_end, CommandState::NoResult),
            };
            intervals.push(call.started.zip(end).map(|(s, e)| (s, e.max(s))));
            states.push(state);
        }

        // Commands can end after the last log line: a killed run's open call does.
        let last_command_end = intervals.iter().flatten().map(|i| i.1).max();
        let end = if active {
            self.last_at.map(|t| t.max(now))
        } else {
            self.last_at.max(last_command_end)
        };
        let total_ms = match (self.first_at, end) {
            (Some(s), Some(e)) => millis(s, e),
            _ => 0,
        };

        let mut idle = self.idle.clone();
        if let Some(end) = end.filter(|_| active) {
            let idle_from = match self.session_ended {
                Some(ended) => ended.or(self.last_at),
                None if facts.waiting => self.last_at,
                None => self.open_gap,
            };
            if let Some(from) = idle_from.filter(|from| *from < end) {
                idle.push((from, end));
            }
        }

        let commands_ms = union_ms(intervals.iter().flatten().copied());
        // A late result can stretch a call over an idle gap; count that time as command time.
        let covered_ms = union_ms(intervals.iter().flatten().copied().chain(idle.clone()));
        let idle_ms = covered_ms - commands_ms;
        let model_ms = (total_ms - covered_ms).max(0);
        let working_ms = total_ms - idle_ms;
        let commands_pct = (working_ms > 0)
            .then(|| (commands_ms as f64 * 100.0 / working_ms as f64).round() as i64)
            .map(|pct| pct.clamp(0, 100));

        let mut sections: Vec<TimelineSection> = self
            .sections
            .iter()
            .enumerate()
            .map(|(i, section)| {
                let next = self.sections[i + 1..].iter().find_map(|s| s.at).or(end);
                TimelineSection {
                    heading: section.heading.clone(),
                    started_at: section.at.map(format_time),
                    offset_ms: self.first_at.zip(section.at).map(|(s, e)| millis(s, e)),
                    duration_ms: section.at.zip(next).map(|(s, e)| millis(s, e)),
                    commands_ms: union_ms(
                        self.calls
                            .iter()
                            .zip(&intervals)
                            .filter(|(c, _)| c.section == i)
                            .filter_map(|(_, interval)| *interval),
                    ),
                    commands: Vec::new(),
                }
            })
            .collect();
        for (i, call) in self.calls.iter().enumerate() {
            let overlaps = intervals[i].is_some_and(|(start, end)| {
                intervals.iter().enumerate().any(|(j, other)| {
                    j != i && other.is_some_and(|(s, e)| s.max(start) < e.min(end))
                })
            });
            sections[call.section].commands.push(TimelineCommand {
                tool_use_id: call.id.clone(),
                label: call.label.clone(),
                started_at: call.started.map(format_time),
                duration_ms: intervals[i].map(|(s, e)| millis(s, e)),
                state: states[i],
                overlaps,
            });
        }

        let open: Vec<usize> = (0..self.calls.len())
            .filter(|&i| states[i] == CommandState::Running)
            .collect();
        let current = open
            .iter()
            // Calls without a time come last; equal times keep log order.
            .min_by_key(|&&i| (self.calls[i].started.is_none(), self.calls[i].started))
            .map(|&i| CurrentCommand {
                label: self.calls[i].label.clone(),
                started_at: self.calls[i].started.map(format_time),
                running_ms: intervals[i].map(|(s, e)| millis(s, e)),
                others: open.len() - 1,
            });

        StepTimeline {
            log_found: self.log_found,
            started_at: self.first_at.map(format_time),
            total_ms,
            commands_ms,
            model_ms,
            idle_ms,
            commands_pct,
            turns: facts.turns.or(self.result_turns),
            cost_usd: facts.cost_usd.or(self.result_cost_usd),
            sections,
            current,
            latest_update: self.latest_update.as_ref().map(|(text, _)| text.clone()),
            latest_update_at: self
                .latest_update
                .as_ref()
                .and_then(|(_, at)| at.map(format_time)),
            progress: self.progress.clone(),
        }
    }
}

fn content_blocks(event: &Value) -> impl Iterator<Item = &Value> {
    event
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

pub(crate) fn parse_time(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

fn format_time(t: Time) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Milliseconds from `start` to `end`, never negative.
fn millis(start: Time, end: Time) -> i64 {
    (end - start).num_milliseconds().max(0)
}

/// Length of the union of `intervals`: overlapping time counts once.
fn union_ms(intervals: impl Iterator<Item = Interval>) -> i64 {
    let mut sorted: Vec<Interval> = intervals.collect();
    sorted.sort();
    let mut total = 0;
    let mut covered_to: Option<Time> = None;
    for (start, end) in sorted {
        let from = covered_to.map_or(start, |t| t.max(start));
        total += millis(from, end);
        covered_to = Some(covered_to.map_or(end, |t| t.max(end)));
    }
    total
}

/// The first non-empty line of `text` with secrets redacted, cut to [`MAX_LABEL_CHARS`].
fn clean(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let redacted = redact_secrets(line);
    if redacted.chars().count() <= MAX_LABEL_CHARS {
        return redacted;
    }
    let cut: String = redacted.chars().take(MAX_LABEL_CHARS).collect();
    format!("{}…", cut.trim_end())
}

/// `line` without a leading list dash and surrounding backticks or `**`.
fn undecorated(line: &str) -> &str {
    let mut line = line.trim();
    line = line.strip_prefix("- ").unwrap_or(line).trim();
    for mark in ["**", "`", "**"] {
        if let Some(inner) = line
            .strip_prefix(mark)
            .and_then(|rest| rest.strip_suffix(mark))
        {
            line = inner.trim();
        }
    }
    line
}

/// The quoted text of a command line that starts with `echo '<text>'` or `echo "<text>"`.
/// More commands may follow the closing quote.
fn echoed_text(line: &str) -> Option<&str> {
    let rest = line.trim_start().strip_prefix("echo ")?.trim_start();
    let quote = rest.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
    rest[1..].split_once(quote).map(|(text, _)| text)
}

/// Parse `[PROGRESS] n/m <label>: <status>`. Anything that doesn't fit is `None`.
fn parse_progress_line(line: &str) -> Option<(u32, u32, &str, &str)> {
    let rest = undecorated(line).strip_prefix(PROGRESS_MARKER)?.trim();
    let (count, rest) = rest.split_once(char::is_whitespace)?;
    let (n, total) = count.split_once('/')?;
    let (n, total) = (n.parse::<u32>().ok()?, total.parse::<u32>().ok()?);
    if total == 0 || n > total {
        return None;
    }
    // The label may itself hold ": ".
    let (label, status) = rest.rsplit_once(": ")?;
    let (label, status) = (label.trim(), status.trim());
    (!label.is_empty() && !status.is_empty()).then_some((n, total, label, status))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// `2026-01-01T00:00:00Z` plus `secs`.
    fn t(secs: i64) -> Time {
        parse_time("2026-01-01T00:00:00Z").unwrap() + chrono::Duration::seconds(secs)
    }

    fn stamp(mut event: Value, secs: Option<i64>) -> String {
        if let Some(secs) = secs {
            event["timestamp"] = json!(format_time(t(secs)));
        }
        event["uuid"] = json!(ulid::Ulid::new().to_string());
        format!("{event}\n")
    }

    fn init(secs: Option<i64>) -> String {
        stamp(json!({"type": "system", "subtype": "init"}), secs)
    }

    fn assistant(secs: Option<i64>, block: Value) -> String {
        stamp(
            json!({"type": "assistant", "parent_tool_use_id": null,
                   "message": {"content": [block]}}),
            secs,
        )
    }

    fn text(secs: i64, text: &str) -> String {
        assistant(Some(secs), json!({"type": "text", "text": text}))
    }

    fn call_block(id: &str) -> Value {
        json!({"type": "tool_use", "id": id, "name": "Bash",
               "input": {"command": "x", "description": format!("run {id}")}})
    }

    fn call(secs: i64, id: &str) -> String {
        assistant(Some(secs), call_block(id))
    }

    fn result_event(secs: Option<i64>, id: &str, is_error: bool) -> String {
        stamp(
            json!({"type": "user", "message": {"content": [
                {"type": "tool_result", "tool_use_id": id, "is_error": is_error,
                 "content": "secret output"}]}}),
            secs,
        )
    }

    fn done(secs: i64, id: &str) -> String {
        result_event(Some(secs), id, false)
    }

    fn session_result(secs: i64) -> String {
        stamp(
            json!({"type": "result", "result": "ok", "num_turns": 7, "total_cost_usd": 1.5}),
            Some(secs),
        )
    }

    fn scan(log: &str) -> TimelineScanner {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), log).unwrap();
        let mut scanner = TimelineScanner::default();
        scanner.read_new(file.path()).unwrap();
        scanner
    }

    fn ended(log: &str) -> StepTimeline {
        scan(log).finish(&TimelineRunFacts::default(), t(100_000))
    }

    fn running(log: &str, now: i64) -> StepTimeline {
        let facts = TimelineRunFacts {
            running: true,
            ..Default::default()
        };
        scan(log).finish(&facts, t(now))
    }

    fn command<'a>(timeline: &'a StepTimeline, id: &str) -> &'a TimelineCommand {
        timeline
            .sections
            .iter()
            .flat_map(|s| &s.commands)
            .find(|c| c.tool_use_id == id)
            .unwrap_or_else(|| panic!("no command {id} in {timeline:?}"))
    }

    #[test]
    fn calls_in_one_turn_each_keep_their_own_duration() {
        let log = [
            init(Some(0)),
            call(10, "a"),
            call(11, "b"),
            call(12, "c"),
            done(15, "b"),
            done(40, "a"),
            done(22, "c"),
            text(50, "Done"),
        ]
        .concat();
        let tl = ended(&log);
        assert_eq!(command(&tl, "a").duration_ms, Some(30_000));
        assert_eq!(command(&tl, "b").duration_ms, Some(4_000));
        assert_eq!(command(&tl, "c").duration_ms, Some(10_000));
        assert!(command(&tl, "a").overlaps && command(&tl, "b").overlaps);
        // Overlapping time counts once: 10 to 40, not 44 s.
        assert_eq!(tl.commands_ms, 30_000);
        assert_eq!(tl.total_ms, 50_000);
        assert_eq!(tl.model_ms, 20_000);
        assert_eq!(tl.commands_pct, Some(60));
    }

    #[test]
    fn long_test_run_keeps_its_time_next_to_a_screenshot_read() {
        let log = [
            init(Some(0)),
            call(1, "tests"),
            call(2, "screenshot"),
            done(302, "tests"),
            done(302, "screenshot"),
            call(310, "later"),
            done(312, "later"),
        ]
        .concat();
        let tl = ended(&log);
        assert_eq!(command(&tl, "tests").duration_ms, Some(301_000));
        assert!(command(&tl, "screenshot").overlaps);
        assert!(!command(&tl, "later").overlaps);
        assert_eq!(tl.commands_ms, 303_000);
        assert!(tl.commands_ms <= tl.total_ms);
    }

    #[test]
    fn sections_are_headed_by_text_updates() {
        let log = [
            init(Some(0)),
            call(1, "a"),
            done(5, "a"),
            text(10, "\nRunning the UI tests\nmore detail"),
            call(12, "b"),
            result_event(Some(20), "b", true),
            text(30, "<<<FLOW_OUTPUT>>>\n{}\n<<<END_FLOW_OUTPUT>>>"),
            session_result(31),
        ]
        .concat();
        let tl = ended(&log);
        let headings: Vec<_> = tl.sections.iter().map(|s| s.heading.as_deref()).collect();
        assert_eq!(
            headings,
            [None, Some("Running the UI tests"), Some("Final output")]
        );
        assert_eq!(tl.sections[0].offset_ms, Some(0));
        assert_eq!(tl.sections[0].duration_ms, Some(10_000));
        assert_eq!(tl.sections[1].offset_ms, Some(10_000));
        assert_eq!(tl.sections[1].duration_ms, Some(20_000));
        assert_eq!(tl.sections[1].commands_ms, 8_000);
        assert_eq!(command(&tl, "b").state, CommandState::Failed);
        assert_eq!(command(&tl, "a").label, "[Bash] run a");
        assert_eq!((tl.turns, tl.cost_usd), (Some(7), Some(1.5)));
        assert!(tl.progress.is_none() && tl.current.is_none());
        // Tool output never reaches the timeline.
        assert!(!serde_json::to_string(&tl).unwrap().contains("secret"));
    }

    #[test]
    fn run_row_wins_over_the_log_for_turns_and_cost() {
        let facts = TimelineRunFacts {
            turns: Some(70),
            cost_usd: Some(3.28),
            ..Default::default()
        };
        let tl = scan(&session_result(1)).finish(&facts, t(5));
        assert_eq!((tl.turns, tl.cost_usd), (Some(70), Some(3.28)));
    }

    #[test]
    fn repeated_tail_is_ignored() {
        let log = [
            init(Some(0)),
            text(1, "Working"),
            call(2, "a"),
            done(9, "a"),
            session_result(10),
        ]
        .concat();
        // The copy starts in the middle of a line.
        let tail = &log[log.len() / 2..];
        assert_eq!(ended(&format!("{log}{tail}")), ended(&log));
    }

    #[test]
    fn repeated_lines_without_uuid_are_ignored() {
        let line = "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"Hi\"}]}}\n";
        assert_eq!(ended(&line.repeat(3)).sections.len(), 1);
    }

    #[test]
    fn incremental_read_equals_full_read_when_lines_appear_before_the_tail() {
        let first = [init(Some(0)), text(1, "Working"), call(2, "a")].concat();
        let tail = first[first.len() / 2..].to_string();
        let second = [done(9, "a"), text(10, "Next"), call(11, "b")].concat();
        let full = format!("{first}{second}{tail}");

        let file = tempfile::NamedTempFile::new().unwrap();
        let mut scanner = TimelineScanner::default();
        std::fs::write(file.path(), format!("{first}{tail}")).unwrap();
        scanner.read_new(file.path()).unwrap();
        std::fs::write(file.path(), &full).unwrap();
        scanner.read_new(file.path()).unwrap();

        let facts = TimelineRunFacts {
            running: true,
            ..Default::default()
        };
        let tl = scanner.finish(&facts, t(20));
        assert_eq!(tl, running(&full, 20));
        assert_eq!(tl.sections.len(), 2);
        assert_eq!(command(&tl, "a").duration_ms, Some(7_000));
    }

    #[test]
    fn partial_last_line_waits_and_a_shorter_log_resets() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let first = text(1, "One");
        let second = text(2, "Two");
        let mut scanner = TimelineScanner::default();
        let facts = TimelineRunFacts::default();
        std::fs::write(file.path(), format!("{first}{}", &second[..20])).unwrap();
        scanner.read_new(file.path()).unwrap();
        assert_eq!(scanner.finish(&facts, t(3)).sections.len(), 1);
        std::fs::write(file.path(), format!("{first}{second}")).unwrap();
        scanner.read_new(file.path()).unwrap();
        assert_eq!(scanner.finish(&facts, t(3)).sections.len(), 2);
        std::fs::write(file.path(), &second).unwrap();
        scanner.read_new(file.path()).unwrap();
        assert_eq!(scanner.finish(&facts, t(3)).sections.len(), 1);
    }

    #[test]
    fn running_step_shows_the_earliest_open_call() {
        let log = [
            init(Some(0)),
            text(5, "Running the tests"),
            call(10, "a"),
            call(11, "b"),
            call(12, "c"),
            done(13, "a"),
        ]
        .concat();
        let tl = running(&log, 71);
        let current = tl.current.as_ref().unwrap();
        assert_eq!(current.label, "[Bash] run b");
        assert_eq!(current.running_ms, Some(60_000));
        assert_eq!(current.others, 1);
        assert_eq!(command(&tl, "b").state, CommandState::Running);
        assert_eq!(tl.total_ms, 71_000);
        assert_eq!(tl.commands_ms, 61_000);
        assert_eq!(tl.latest_update.as_deref(), Some("Running the tests"));
        assert_eq!(tl.latest_update_at, Some(format_time(t(5))));
    }

    #[test]
    fn killed_run_ends_its_open_call_at_the_end_of_the_run() {
        let log = [init(Some(0)), call(10, "a")].concat();
        let facts = TimelineRunFacts {
            ended_at: Some(t(40)),
            ..Default::default()
        };
        let tl = scan(&log).finish(&facts, t(500));
        assert_eq!(command(&tl, "a").state, CommandState::NoResult);
        assert_eq!(command(&tl, "a").duration_ms, Some(30_000));
        assert_eq!(tl.total_ms, 40_000);
        assert!(tl.current.is_none());
    }

    #[test]
    fn time_between_sessions_is_idle() {
        // The second init has no timestamp, so the next line's closes the gap.
        let log = [
            init(Some(0)),
            call(1, "a"),
            done(5, "a"),
            session_result(10),
            init(None),
            call(110, "b"),
            done(115, "b"),
            session_result(120),
        ]
        .concat();
        let tl = ended(&log);
        assert_eq!(tl.total_ms, 120_000);
        assert_eq!(tl.idle_ms, 100_000);
        assert_eq!(tl.commands_ms, 9_000);
        assert_eq!(tl.model_ms, 11_000);
        assert_eq!(tl.commands_pct, Some(45));
    }

    #[test]
    fn call_left_open_by_an_earlier_session_is_not_running() {
        let log = [
            init(Some(0)),
            call(1, "a"),
            text(5, "Waiting"),
            init(Some(60)),
            text(61, "Back"),
        ]
        .concat();
        let tl = running(&log, 70);
        assert_eq!(command(&tl, "a").state, CommandState::NoResult);
        assert_eq!(command(&tl, "a").duration_ms, Some(4_000));
        assert!(tl.current.is_none());
        assert_eq!(tl.idle_ms, 55_000);
    }

    #[test]
    fn waiting_for_feedback_is_idle() {
        let facts = TimelineRunFacts {
            waiting: true,
            ..Default::default()
        };
        let log = [init(Some(0)), text(10, "A question")].concat();
        let tl = scan(&log).finish(&facts, t(100));
        assert_eq!((tl.total_ms, tl.idle_ms), (100_000, 90_000));
        assert_eq!(tl.model_ms, 10_000);
    }

    #[test]
    fn subagent_lines_are_skipped() {
        let sub = stamp(
            json!({"type": "assistant", "parent_tool_use_id": "agent",
                   "message": {"content": [{"type": "text", "text": "[PROGRESS] 1/2 x: pass"},
                                           {"type": "text", "text": "Inner"},
                                           call_block("inner")]}}),
            Some(5),
        );
        let log = [init(Some(0)), call(1, "agent"), sub, done(9, "agent")].concat();
        let tl = ended(&log);
        assert_eq!(tl.sections.len(), 1);
        assert_eq!(tl.sections[0].commands.len(), 1);
        assert!(tl.latest_update.is_none() && tl.progress.is_none());
    }

    #[test]
    fn missing_timestamps_give_no_duration() {
        let log = [
            assistant(None, call_block("a")),
            result_event(None, "a", false),
            assistant(None, call_block("b")),
        ]
        .concat();
        let tl = running(&log, 10);
        assert_eq!(command(&tl, "a").duration_ms, None);
        assert_eq!(command(&tl, "a").state, CommandState::Done);
        assert_eq!(tl.started_at, None);
        assert_eq!((tl.total_ms, tl.commands_pct), (0, None));
        assert_eq!(tl.current.as_ref().unwrap().running_ms, None);
    }

    #[test]
    fn missing_log_differs_from_an_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.log");
        let facts = TimelineRunFacts::default();
        assert!(!load_timeline_at(&path, &facts, t(0)).unwrap().log_found);
        std::fs::write(&path, "").unwrap();
        let tl = load_timeline_at(&path, &facts, t(0)).unwrap();
        assert!(tl.log_found && tl.sections.is_empty());
    }

    #[test]
    fn progress_lines_parse() {
        for line in [
            "[PROGRESS] 7/12 Retry works: pass",
            "  - [PROGRESS] 7/12 Retry works: pass",
            "`[PROGRESS] 7/12 Retry works: pass`",
            "**[PROGRESS] 7/12 Retry works: pass**",
        ] {
            assert_eq!(
                parse_progress_line(line),
                Some((7, 12, "Retry works", "pass")),
                "{line}"
            );
        }
        assert_eq!(
            parse_progress_line("[PROGRESS] 1/2 MCP: shows it: needs_person"),
            Some((1, 2, "MCP: shows it", "needs_person"))
        );
        for line in [
            "[PROGRESS] 13/12 x: pass",
            "[PROGRESS] 0/0 x: pass",
            "[PROGRESS] 1/2 no status",
            "[PROGRESS] one/2 x: pass",
            "[PROGRESS] 1/2",
            "[PROGRESS]",
            "I will write [PROGRESS] 1/2 x: pass",
        ] {
            assert_eq!(parse_progress_line(line), None, "{line}");
        }
    }

    #[test]
    fn progress_counts_without_becoming_an_update() {
        let log = [
            init(Some(0)),
            text(1, "Checking the criteria"),
            text(2, "[PROGRESS] 1/3 First: pass"),
            text(3, "[PROGRESS] 2/3 Second: fail\n[PROGRESS] 9/3 Bad: pass"),
            text(4, "[PROGRESS] 2/3 Second: pass\nMoving on"),
        ]
        .concat();
        let tl = ended(&log);
        let progress = tl.progress.unwrap();
        assert_eq!((progress.done, progress.total), (2, 3));
        assert!(progress.provisional);
        let items: Vec<_> = progress
            .items
            .iter()
            .map(|i| (i.label.as_str(), i.status.as_str()))
            .collect();
        assert_eq!(items, [("First", "pass"), ("Second", "pass")]);
        assert_eq!(tl.sections.len(), 2);
        assert_eq!(tl.latest_update.as_deref(), Some("Moving on"));
    }

    fn bash(secs: i64, id: &str, command: &str) -> String {
        assistant(
            Some(secs),
            json!({"type": "tool_use", "id": id, "name": "Bash",
                   "input": {"command": command, "description": format!("run {id}")}}),
        )
    }

    /// The count shows while the command that carries the lines still runs.
    #[test]
    fn progress_lines_echoed_by_a_command_count_when_it_starts() {
        let log = [
            init(Some(0)),
            bash(
                1,
                "a",
                "echo '[PROGRESS] 1/4 First: pass'\necho '[PROGRESS] 2/4 Second: fail'\ncargo test",
            ),
            done(2, "a"),
            bash(3, "b", "echo \"[PROGRESS] 3/4 Third: pass\" && cargo build"),
        ]
        .concat();
        let tl = running(&log, 4);
        assert_eq!(tl.current.unwrap().label, "[Bash] run b");
        let progress = tl.progress.unwrap();
        assert_eq!((progress.done, progress.total), (3, 4));
        let items: Vec<_> = progress
            .items
            .iter()
            .map(|i| (i.label.as_str(), i.status.as_str()))
            .collect();
        assert_eq!(
            items,
            [("First", "pass"), ("Second", "fail"), ("Third", "pass")]
        );
    }

    /// Reading, searching or writing a file that holds such a line is not progress.
    #[test]
    fn only_an_echo_at_the_start_of_a_line_reports_progress() {
        for command in [
            "grep -rn '[PROGRESS] 1/2 x: pass' .",
            "printf '%s' '[PROGRESS] 1/2 x: pass' > f",
            "cat <<'E'\n[PROGRESS] 1/2 x: pass\nE",
            "echo [PROGRESS] 1/2 x: pass",
            "echo '[PROGRESS] 1/2 x: pass",
            "echo 'see [PROGRESS] 1/2 x: pass'",
            "echo ''",
            "echo ",
        ] {
            let tl = ended(&[init(Some(0)), bash(1, "a", command), done(2, "a")].concat());
            assert_eq!(tl.progress, None, "{command}");
        }
        // What a command prints is not read either.
        let printed = stamp(
            json!({"type": "user", "message": {"content": [
                {"type": "tool_result", "tool_use_id": "a", "content": "[PROGRESS] 1/2 x: pass"}]}}),
            Some(2),
        );
        let tl = ended(&[init(Some(0)), bash(1, "a", "cat notes"), printed].concat());
        assert_eq!(tl.progress, None);
    }

    #[test]
    fn headings_are_redacted_and_cut() {
        assert_eq!(clean("api_key=abc123"), "api_key=[REDACTED]");
        let long = clean(&"é".repeat(400));
        assert_eq!(long.chars().count(), MAX_LABEL_CHARS + 1);
    }

    /// An agent run with the given status and its own log file holding `log`.
    fn logged_run(status: &str, log: &str) -> AgentRun {
        let id = ulid::Ulid::new().to_string();
        std::fs::create_dir_all(crate::config::agent_log_dir()).unwrap();
        std::fs::write(crate::config::agent_log_path(&id).unwrap(), log).unwrap();
        serde_json::from_value(json!({
            "id": id, "prompt": "p", "status": status,
            "started_at": "2026-01-01T00:00:00Z",
        }))
        .unwrap()
    }

    fn append(run: &AgentRun, lines: &str) {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(run.log_path().unwrap())
            .unwrap()
            .write_all(lines.as_bytes())
            .unwrap();
    }

    fn cached_logs(cache: &TimelineCache) -> Vec<PathBuf> {
        cache.with_scanners(|cached| cached.by_log.keys().cloned().collect())
    }

    #[test]
    fn cached_timeline_equals_an_uncached_one() {
        let cache = TimelineCache::default();
        let first = [
            init(Some(0)),
            text(1, "Working"),
            call(2, "a"),
            call(3, "b"),
        ]
        .concat();
        let mut run = logged_run("running", &first);
        let load = |run: &AgentRun, now: i64| {
            let cached = cache.load(run, t(now)).unwrap();
            assert_eq!(cached, load_timeline(run, t(now)).unwrap());
            cached
        };
        assert_eq!(load(&run, 5).commands_ms, 3_000);

        append(
            &run,
            &[done(8, "a"), done(9, "b"), text(10, "Next")].concat(),
        );
        let tl = load(&run, 20);
        assert_eq!((tl.sections.len(), tl.commands_ms), (2, 7_000));

        append(&run, &session_result(30));
        run.status = AgentRunStatus::Completed;
        run.ended_at = Some(format_time(t(31)));
        assert_eq!(load(&run, 500).total_ms, 30_000);
        // Nothing is cached any more, and the answer is the same.
        assert_eq!(load(&run, 500).total_ms, 30_000);
    }

    #[test]
    fn repeated_load_does_not_read_the_old_part_of_the_log() {
        let cache = TimelineCache::default();
        let old = text(1, "Old");
        let run = logged_run("running", &[old.clone(), text(2, "Middle")].concat());
        cache.load(&run, t(3)).unwrap();

        // Whoever reads the first line again no longer finds its section.
        let path = run.log_path().unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[..old.len() - 1].fill(b'x');
        std::fs::write(&path, bytes).unwrap();
        append(&run, &text(4, "New"));

        let headings = |tl: StepTimeline| -> Vec<String> {
            tl.sections.into_iter().filter_map(|s| s.heading).collect()
        };
        assert_eq!(
            headings(cache.load(&run, t(5)).unwrap()),
            ["Old", "Middle", "New"]
        );
        assert_eq!(
            headings(load_timeline(&run, t(5)).unwrap()),
            ["Middle", "New"]
        );
    }

    #[test]
    fn cache_drops_ended_and_missing_logs_and_stays_bounded() {
        let cache = TimelineCache::default();
        let mut first = logged_run("running", &text(1, "One"));
        cache.load(&first, t(2)).unwrap();
        assert_eq!(cached_logs(&cache).len(), 1);
        first.status = AgentRunStatus::Failed;
        cache.load(&first, t(2)).unwrap();
        assert!(cached_logs(&cache).is_empty());

        let missing = logged_run("running", "");
        std::fs::remove_file(missing.log_path().unwrap()).unwrap();
        assert!(!cache.load(&missing, t(2)).unwrap().log_found);
        assert!(cached_logs(&cache).is_empty());

        let runs: Vec<AgentRun> = (0..=MAX_CACHED_TIMELINES)
            .map(|_| logged_run("running", &text(1, "One")))
            .collect();
        for run in &runs {
            cache.load(run, t(2)).unwrap();
            // The first run stays in use, so the second is the oldest.
            cache.load(&runs[0], t(2)).unwrap();
        }
        let logs = cached_logs(&cache);
        assert_eq!(logs.len(), MAX_CACHED_TIMELINES);
        assert!(logs.contains(&runs[0].log_path().unwrap()));
        assert!(!logs.contains(&runs[1].log_path().unwrap()));
    }

    #[test]
    fn panic_while_reading_does_not_disable_the_timeline() {
        let cache = TimelineCache::default();
        let run = logged_run("running", &text(1, "One"));
        let expected = cache.load(&run, t(2)).unwrap();
        let scanner = cache.scanner(&run.log_path().unwrap());
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut scanner = scanner.lock().unwrap();
            scanner.sections.clear();
            panic!("while reading");
        }));
        assert!(panicked.is_err() && scanner.is_poisoned());
        assert_eq!(cache.load(&run, t(2)).unwrap(), expected);
        assert!(!scanner.is_poisoned());
    }
}
