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

use std::io::Write;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use regex_lite::Regex;
use runkon_flow::constants::{PROGRESS_DOING_MAX_CHARS, PROGRESS_LINE_MAX_BYTES, PROGRESS_MARKER};

use super::readers::clean_line;

/// The least time between two lines, except before a check's first.
const MIN_GAP: Duration = Duration::from_secs(2);
/// How long unchanged progress stands before its line is printed again.
const REPEAT: Duration = Duration::from_secs(30);
/// The most bytes of one line a [`Scanner`] keeps; the rest of the line is dropped.
const SCAN_LINE_MAX: usize = 4096;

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
    /// Its own newest valid progress line, without the `\n`.
    own: Option<Vec<u8>>,
    /// nextest printed its summary: it then prints the failures again with their old counters,
    /// which are ignored until the next run starts.
    recap: bool,
}

impl Feed {
    fn line(&mut self, line: &[u8]) {
        if line.starts_with(PROGRESS_MARKER.as_bytes()) {
            if is_progress_line(line) {
                self.own = Some(line.to_vec());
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
}

impl Reporter {
    pub(super) fn new(sink: Box<dyn Write + Send>) -> Reporter {
        Reporter {
            sink: Some(sink),
            ..Reporter::silent()
        }
    }

    pub(super) fn stderr() -> Reporter {
        Reporter::new(Box::new(std::io::stderr()))
    }

    /// A reporter that prints nothing.
    pub(super) fn silent() -> Reporter {
        Reporter {
            sink: None,
            min_gap: MIN_GAP,
            repeat: REPEAT,
            name: String::new(),
            feed: Arc::default(),
            last: None,
        }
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
        Arc::clone(&self.feed)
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
