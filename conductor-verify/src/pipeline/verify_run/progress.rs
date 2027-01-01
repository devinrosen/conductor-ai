//! How far verify is (#4329): the progress lines `conductor pipeline verify` prints on stderr,
//! which the engine shows for the running step.
//!
//! - [`Feed`] is what one command has printed so far, as far as progress goes: nextest's counter,
//!   or the command's own newest progress line. The threads that drain the command's output fill
//!   it through a [`Scanner`] per stream. Each command gets a feed of its own, so a background
//!   process that outlives its command can't write into the next one's progress.
//! - [`Reporter`] prints. The runner's wait loop calls [`Reporter::tick`], so a slow stderr never
//!   holds up reading a command's output.
//!
//! A line is printed when a check starts, then at most every [`MIN_GAP`] when the progress
//! changed. When it hasn't changed for [`REPEAT`] the last line is printed again, but only if the
//! command printed something since: a silent command can then be reported as stalled (#4123).
//!
//! The reporter also owns the copy of the commands' output on stderr ([`super::echo`], #4472)
//! and verify's warnings, which it prints again at the end, after the copied output.
//!
//! Events (#4760): in a script step the reporter also holds the step's events file
//! ([`Relay`]), and each command gets one of its own ([`Reporter::command_events`]). The wait
//! loop passes what it reports on ([`Reporter::relay_events`]): a `progress` event is the
//! command's own progress, as a valid progress line is, and the newer of the two wins by time;
//! a wait is written to the step's file at once. When the command ends with a wait still open,
//! [`Reporter::end_events`] clears it. A problem with an event is a warning, never a failure.
//!
//! Quiet commands (#4619): the feed also records whether the command progressed and whether it
//! printed an invalid progress line. In plain verify in a script step
//! ([`Reporter::watch_quiet_from_env`]), the runner asks for that after a repo command passed
//! ([`Reporter::last_quiet`]) and warns once a command about one that ran long without progress
//! ([`Reporter::warn_quiet`], [`super::quiet`]).

use std::collections::HashSet;
use std::io::Write;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use regex_lite::Regex;
use runkon_events::{ScriptEvent, StampedEvent};
use runkon_flow::constants::{PROGRESS_DOING_MAX_CHARS, PROGRESS_LINE_MAX_BYTES, PROGRESS_MARKER};

/// The most polls of a command's events file when it ends (64 KiB each).
const END_POLLS: usize = 1024;

use super::echo::{Echo, EchoFeed, HEADER_PREFIX};
use super::events::{CommandEvents, Relay};
use super::quiet::{quiet_after_in, quiet_warning, Quiet};
use super::readers::clean_line;

/// The least time between two lines, except before a check's first.
const MIN_GAP: Duration = Duration::from_secs(2);
/// How long unchanged progress stands before its line is printed again.
const REPEAT: Duration = Duration::from_secs(30);
/// The most bytes of one line a [`Scanner`] keeps; the rest of the line is dropped.
const SCAN_LINE_MAX: usize = 4096;
/// The line before the warnings printed again at the end (#4472).
pub(super) const WARNINGS_AGAIN: &str = "verify: its warnings again, after the commands' output:";

/// nextest's status line of a finished test: `PASS [   0.208s] (1181/3378) crate test`, with any
/// status (`LEAK`, `FAIL + LEAK`, `TRY 1 FAIL`, `FLAKY 2/3`, `SIGABRT`, …).
static COUNTER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*[A-Z][A-Z0-9 +/-]* \[[^\]]*\]\s*\(\s*([0-9]+)/([0-9]+)\)\s")
        .expect("a valid regex")
});
/// The line nextest starts a run with.
static STARTING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*Starting [0-9]+ tests? across").expect("a valid regex"));

/// Whether `line` (without its `\n`) is a progress line the engine accepts. The rules are those
/// of runkon-flow's `parse_progress_line` (`executors/script_live.rs`), which isn't public: the
/// marker at byte 0, at most [`PROGRESS_LINE_MAX_BYTES`] without the line ending, UTF-8, and a
/// JSON object whose `doing` is a string and whose `done` and `total` are absent, null or
/// non-negative integers.
fn is_progress_line(line: &[u8]) -> bool {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    if line.len() > PROGRESS_LINE_MAX_BYTES {
        return false;
    }
    let Some(value) = line
        .strip_prefix(PROGRESS_MARKER.as_bytes())
        .and_then(|rest| std::str::from_utf8(rest).ok())
        .and_then(|rest| serde_json::from_str::<serde_json::Value>(rest.trim()).ok())
    else {
        return false;
    };
    let count_ok = |key: &str| {
        value
            .get(key)
            .is_none_or(|v| v.is_null() || v.as_u64().is_some())
    };
    value.get("doing").is_some_and(|d| d.is_string()) && count_ok("done") && count_ok("total")
}

/// The progress of one command, as its output tells it.
#[derive(Debug, Default)]
pub(super) struct Feed {
    /// It printed something since the last progress line.
    printed: bool,
    /// nextest's newest counter.
    count: Option<(u64, u64)>,
    /// Its own newest valid progress line, without the `\n`, from a line it printed or a
    /// `progress` event it reported.
    own: Option<Vec<u8>>,
    /// When `own` was reported: when its line was read, or its event's time.
    own_at: Option<DateTime<Utc>>,
    /// nextest printed its summary: it then prints the failures again with their old counters,
    /// which are ignored until the next run starts.
    recap: bool,
    /// It printed a progress line that isn't valid (#4619).
    invalid_line: bool,
    /// It reported a `progress` event, valid or not (#4619).
    reported: bool,
}

impl Feed {
    /// The command reported how far it is: its own valid line, a `progress` event or nextest's
    /// counter. A wait never reaches the feed, so it doesn't count (#4619).
    pub(super) fn progressed(&self) -> bool {
        self.own.is_some() || self.count.is_some() || self.reported
    }

    /// What the feed says about the command's progress, for the quiet-command warning.
    pub(super) fn quiet(&self) -> Quiet {
        Quiet {
            progressed: self.progressed(),
            invalid_line: self.invalid_line,
        }
    }

    /// A `progress` event of the command, reported at `at` (#4760): the same line as a valid
    /// progress line of its own. It counts as output for the repeat of an unchanged line.
    pub(super) fn event(
        &mut self,
        doing: &str,
        done: Option<u64>,
        total: Option<u64>,
        at: DateTime<Utc>,
    ) {
        self.printed = true;
        self.reported = true;
        let mut progress = serde_json::json!({ "doing": doing });
        if let Some(done) = done {
            progress["done"] = done.into();
        }
        if let Some(total) = total {
            progress["total"] = total.into();
        }
        let line = format!("{PROGRESS_MARKER} {progress}").into_bytes();
        if is_progress_line(&line) {
            self.set_own(line, at);
        }
    }

    /// `line` becomes the command's own progress, unless what it has is newer than `at`.
    fn set_own(&mut self, line: Vec<u8>, at: DateTime<Utc>) {
        if self.own_at.is_some_and(|own_at| at < own_at) {
            return;
        }
        self.own = Some(line);
        self.own_at = Some(at);
    }

    fn line(&mut self, line: &[u8]) {
        if line.starts_with(PROGRESS_MARKER.as_bytes()) {
            if is_progress_line(line) {
                self.set_own(line.to_vec(), Utc::now());
            } else {
                self.invalid_line = true;
            }
            return;
        }
        if self.recap {
            // "Starting" always begins with a capital S, so most lines aren't cleaned.
            if line.contains(&b'S') && STARTING.is_match(&clean_line(line)) {
                self.recap = false;
            }
            return;
        }
        // Both lines looked for have a `[`; most other output doesn't.
        if !line.contains(&b'[') {
            return;
        }
        let text = clean_line(line);
        if text.trim_start().starts_with("Summary [") {
            self.recap = true;
        } else if text.contains('(') {
            if let Some(c) = COUNTER.captures(&text) {
                if let (Ok(done), Ok(total)) = (c[1].parse(), c[2].parse()) {
                    self.count = Some((done, total));
                }
            }
        }
    }
}

/// Lock `feed`, whatever a panicking thread left: it is for display only.
fn lock(feed: &Mutex<Feed>) -> MutexGuard<'_, Feed> {
    feed.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Splits one output stream into lines for a [`Feed`], in bounded memory. A last line without a
/// newline is ignored, as the engine does.
pub(super) struct Scanner {
    feed: Arc<Mutex<Feed>>,
    line: Vec<u8>,
}

impl Scanner {
    pub(super) fn new(feed: Arc<Mutex<Feed>>) -> Scanner {
        Scanner {
            feed,
            line: Vec::new(),
        }
    }

    pub(super) fn push(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        let mut feed = lock(&self.feed);
        feed.printed = true;
        for part in chunk.split_inclusive(|b| *b == b'\n') {
            let (text, ended) = match part.strip_suffix(b"\n") {
                Some(text) => (text, true),
                None => (part, false),
            };
            let room = SCAN_LINE_MAX - self.line.len();
            self.line.extend_from_slice(&text[..text.len().min(room)]);
            if ended {
                feed.line(&self.line);
                self.line.clear();
            }
        }
    }
}

/// Prints the progress lines of a run.
pub(super) struct Reporter {
    /// Where the lines go; `None` prints nothing.
    sink: Option<Box<dyn Write + Send>>,
    pub(super) min_gap: Duration,
    repeat: Duration,
    /// The running check's name.
    name: String,
    feed: Arc<Mutex<Feed>>,
    /// The last printed line, without its `\n`, and when; `None` before the first check.
    last: Option<(Vec<u8>, Instant)>,
    /// The copy of the commands' output (#4472); `None` copies nothing.
    echo: Option<Echo>,
    /// Verify's warnings so far, printed again after the commands' output.
    warnings: Vec<String>,
    /// The step's events file, in a script step (#4760).
    relay: Option<Relay>,
    /// How long a repo command may run without progress before it is warned about (#4619);
    /// `None` when verify doesn't judge it.
    quiet_after: Option<Duration>,
    /// The commands already warned about as quiet: one warning a command.
    quiet_warned: HashSet<String>,
    /// The current command got an events file, so a `progress` event of it would be seen.
    events_for_command: bool,
}

impl Reporter {
    fn with(sink: Option<Box<dyn Write + Send>>, echo: Option<Echo>) -> Reporter {
        Reporter {
            sink,
            min_gap: MIN_GAP,
            repeat: REPEAT,
            name: String::new(),
            feed: Arc::default(),
            last: None,
            echo,
            warnings: Vec::new(),
            relay: None,
            quiet_after: None,
            quiet_warned: HashSet::new(),
            events_for_command: false,
        }
    }

    /// The reporter, warning about the repo commands that ran long without progress when
    /// verify runs in a script step: `RUNKON_EVENT` set and the step's events file there
    /// (#4619). Only plain verify calls it.
    pub(super) fn watch_quiet_from_env(mut self) -> Reporter {
        self.quiet_after = quiet_after_in(
            std::env::var_os(runkon_events::EVENT_COMMAND_VAR).as_deref(),
            self.relay.is_some(),
        );
        self
    }

    /// The reporter, warning about a repo command without progress that ran `after` or longer.
    /// No test reads the process's environment.
    #[cfg(test)]
    pub(super) fn with_quiet_after(mut self, after: Duration) -> Reporter {
        self.quiet_after = Some(after);
        self
    }

    /// What the last command showed about its progress; `None` when verify doesn't judge it,
    /// or when the command had no events file, so a `progress` event of it couldn't be seen.
    /// The feed is still the last command's: [`Reporter::command`] is called only at the start
    /// of `exec::run_watched`, so it is read before the next command replaces it.
    pub(super) fn last_quiet(&self) -> Option<Quiet> {
        (self.quiet_after.is_some() && self.events_for_command)
            .then(|| lock(&self.feed).quiet())
    }

    /// Warn once about `command`, which passed after running `ran`, if it ran long enough
    /// without progress ([`quiet_warning`]).
    pub(super) fn warn_quiet(&mut self, command: &str, ran: Duration, quiet: &Quiet) {
        let Some(after) = self.quiet_after else {
            return;
        };
        if self.quiet_warned.contains(command) {
            return;
        }
        if let Some(msg) = quiet_warning(command, ran, quiet, after) {
            self.warn(&msg);
            self.quiet_warned.insert(command.to_string());
        }
    }

    /// Progress lines into `sink`; the commands' output isn't copied.
    #[cfg(test)]
    pub(super) fn new(sink: Box<dyn Write + Send>) -> Reporter {
        Reporter::with(Some(sink), None)
    }

    /// Progress lines and the copy of the commands' output on stderr, and the commands'
    /// events passed on to the step's events file when verify runs in a script step.
    pub(super) fn stderr() -> Reporter {
        let mut r = Reporter::with(
            Some(Box::new(std::io::stderr())),
            Some(Echo::new(Box::new(std::io::stderr()))),
        );
        match Relay::from_env() {
            Ok(relay) => r.relay = relay,
            Err(e) => r.warn(&format!("verify: {e}")),
        }
        r
    }

    /// The reporter, passing the commands' events on to `channel`. No test reads the
    /// process's environment: the tests themselves may run in a script step.
    #[cfg(test)]
    pub(super) fn with_relay(mut self, channel: runkon_events::Channel) -> Reporter {
        self.relay = Some(Relay::new(channel).expect("a channel the test can write"));
        self
    }

    /// Progress lines into `sink` and the copy of the commands' output into `echo`.
    #[cfg(test)]
    pub(super) fn with_echo(sink: Box<dyn Write + Send>, echo: Box<dyn Write + Send>) -> Reporter {
        Reporter::with(Some(sink), Some(Echo::new(echo)))
    }

    /// A reporter that prints nothing.
    pub(super) fn silent() -> Reporter {
        Reporter::with(None, None)
    }

    /// The copy of the next command's output, opened by its header line `==> <check>:
    /// <command>`. The feed is closed when the command has ended.
    pub(super) fn echo_command(&mut self, command: &str) -> EchoFeed {
        let Some(echo) = &self.echo else {
            return EchoFeed::none();
        };
        let command: String = command.chars().filter(|c| !c.is_control()).collect();
        let header = if self.name.is_empty() {
            format!("{HEADER_PREFIX}{command}")
        } else {
            format!("{HEADER_PREFIX}{}: {command}", self.name)
        };
        echo.line(&header);
        echo.feed()
    }

    /// Print the warning `msg` as `WARNING: <msg>`, and keep it to print again after the
    /// commands' output ([`Reporter::finish`]): the engine keeps only the newest part of a
    /// script's log.
    pub(super) fn warn(&mut self, msg: &str) {
        let line = format!("WARNING: {msg}");
        match &self.echo {
            Some(echo) => echo.line(&line),
            // A failed write is ignored, as `eprintln!` would panic on a closed stderr.
            None => {
                let _ = writeln!(std::io::stderr(), "{line}");
            }
        }
        self.warnings.push(line);
    }

    /// The run is over: print the warnings again when a command's output was copied after
    /// them, then let the copy end ([`Echo::finish`]). Idempotent; dropping the reporter does
    /// it too.
    pub(super) fn finish(&mut self) {
        let Some(mut echo) = self.echo.take() else {
            return;
        };
        if echo.copied_any() && !self.warnings.is_empty() {
            echo.line(WARNINGS_AGAIN);
            for w in &self.warnings {
                echo.line(w);
            }
        }
        echo.finish();
    }

    /// The check `name` starts: its first line is always printed.
    pub(super) fn start(&mut self, name: &str, now: Instant) {
        self.name = name
            .chars()
            .filter(|c| !c.is_control())
            .take(PROGRESS_DOING_MAX_CHARS)
            .collect();
        self.feed = Arc::default();
        self.print(self.line(None), now);
    }

    /// The feed of the check's next command.
    pub(super) fn command(&mut self) -> Arc<Mutex<Feed>> {
        self.feed = Arc::default();
        self.events_for_command = false;
        Arc::clone(&self.feed)
    }

    /// The events file of the next command, beside its log `log`; `None` outside a script
    /// step, and when it can't be made (a warning: the command then runs without one).
    pub(super) fn command_events(&mut self, log: &std::path::Path) -> Option<CommandEvents> {
        let format = self.relay.as_ref()?.format().to_string();
        match CommandEvents::create(log, &format) {
            Ok(events) => {
                self.events_for_command = true;
                Some(events)
            }
            Err(e) => {
                self.warn(&format!(
                    "verify: {}: {e}; the command runs without events",
                    self.name
                ));
                None
            }
        }
    }

    /// Pass on what the command reported since the last call: a `progress` event goes into its
    /// feed, a wait to the step's events file, and an event that can't be read is a warning.
    pub(super) fn relay_events(&mut self, events: &mut CommandEvents) {
        let polled = events.poll();
        for problem in &polled.problems {
            self.warn(&format!("verify: {}: {problem}", self.name));
        }
        for stamped in &polled.events {
            match &stamped.event {
                ScriptEvent::Progress { doing, done, total } => {
                    lock(&self.feed).event(doing, *done, *total, stamped.at)
                }
                ScriptEvent::WaitPerson { .. }
                | ScriptEvent::WaitQuiet { .. }
                | ScriptEvent::WaitClear => self.pass_on(events, stamped),
                _ => {}
            }
        }
    }

    /// The command has ended: pass on what it reported last, then clear the wait it left open,
    /// however it ended. Its file isn't read again, so a background process's late event never
    /// reaches the next command.
    pub(super) fn end_events(&mut self, events: Option<CommandEvents>) {
        let Some(mut events) = events else {
            return;
        };
        // One poll reads at most 64 KiB, so poll until the file has nothing more. A writer that
        // never stops can't keep this going: the number of polls is capped, with a warning.
        let mut drained = false;
        for _ in 0..END_POLLS {
            let before = events.offset();
            self.relay_events(&mut events);
            if events.offset() == before {
                drained = true;
                break;
            }
        }
        if !drained {
            self.warn(&format!(
                "verify: {}: the events file was not read to its end; later events were dropped",
                self.name
            ));
        }
        if events.open_wait() {
            self.pass_on(&mut events, &StampedEvent::now(ScriptEvent::WaitClear));
        }
    }

    /// Write `event` to the step's events file. A failed write is a warning, once a command.
    fn pass_on(&mut self, events: &mut CommandEvents, event: &StampedEvent) {
        let Some(Err(e)) = self.relay.as_ref().map(|relay| relay.write(event)) else {
            return;
        };
        if !events.write_warned {
            events.write_warned = true;
            self.warn(&format!(
                "verify: {}: a wait could not be passed on to the step: {e}",
                self.name
            ));
        }
    }

    /// Print the command's progress if a line is due.
    pub(super) fn tick(&mut self, now: Instant) {
        let Some((last, at)) = &self.last else {
            return;
        };
        let since = now.saturating_duration_since(*at);
        let line = {
            let mut feed = lock(&self.feed);
            let line = feed.own.clone().unwrap_or_else(|| self.line(feed.count));
            let due = if line == *last {
                feed.printed && since >= self.repeat
            } else {
                since >= self.min_gap
            };
            if !due {
                return;
            }
            feed.printed = false;
            line
        };
        self.print(line, now);
    }

    /// Verify's own line for the running check. The name is cut to
    /// [`PROGRESS_DOING_MAX_CHARS`], which keeps the line under the engine's limit.
    fn line(&self, count: Option<(u64, u64)>) -> Vec<u8> {
        let mut progress = serde_json::json!({ "doing": self.name });
        if let Some((done, total)) = count {
            progress["done"] = done.into();
            progress["total"] = total.into();
        }
        format!("{PROGRESS_MARKER} {progress}").into_bytes()
    }

    /// Print `line` with one write. A failed write is ignored (`eprintln!` would panic on a
    /// closed stderr): progress never changes the result.
    fn print(&mut self, line: Vec<u8>, now: Instant) {
        let Some(sink) = &mut self.sink else {
            return;
        };
        let mut bytes = line.clone();
        bytes.push(b'\n');
        let _ = sink.write_all(&bytes).and_then(|()| sink.flush());
        self.last = Some((line, now));
    }
}

impl Drop for Reporter {
    fn drop(&mut self) {
        self.finish();
    }
}

/// A sink for the progress lines that a test can read, shared by the tests of this module and of
/// `verify_run`.
#[cfg(test)]
#[derive(Clone, Default)]
pub(super) struct SharedSink(Arc<Mutex<Vec<u8>>>);

#[cfg(test)]
impl Write for SharedSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
impl SharedSink {
    /// What was printed since the last call.
    pub(super) fn take(&self) -> String {
        String::from_utf8(std::mem::take(&mut *self.0.lock().unwrap())).unwrap()
    }
}

#[cfg(test)]
mod tests;
