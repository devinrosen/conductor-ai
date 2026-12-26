//! The copy of the commands' output on verify's stderr (#4472), so a running verify step's log
//! can be followed.
//!
//! - [`Echo`] owns a printer thread and a queue of whole lines. Pushing a line only takes the
//!   queue's lock, so the threads that drain a command's output into its spool never wait on
//!   stderr. The printer writes batches of whole lines of at most [`ECHO_WRITE_MAX`] bytes, one
//!   write each, so a line never interleaves with a progress line on the same pipe.
//! - Copied lines are kept while the queue holds less than [`ECHO_QUEUE_MAX`] bytes of them; the
//!   rest is dropped and counted, and a line says how much before the next line that is printed.
//!   Verify's own lines (a command's header, warnings) are never dropped.
//! - [`EchoFeed`] is what one stream of one command gives: it splits the output into lines in
//!   bounded memory, drops a trailing `\r`, replaces invalid UTF-8, cuts a long line to
//!   [`ECHO_LINE_MAX`] bytes and prefixes each with [`ECHO_PREFIX`], so a copied line never reads
//!   as an engine marker or a progress line. A command's feed is closed when its command has
//!   ended, so a background process that outlives it can't write into the next one's part.

use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

/// What each copied line starts with: not white space, so no engine marker can follow it.
pub(super) const ECHO_PREFIX: &str = "| ";
/// What the line that opens a command starts with.
pub(super) const HEADER_PREFIX: &str = "==> ";
/// The most bytes of one write, at or under `PIPE_BUF` (4096 on Linux, 512 required by POSIX
/// but 4096 on macOS too), so a write to a pipe is never split.
pub(super) const ECHO_WRITE_MAX: usize = 4096;
/// The longest the cut marker can be: ` [… N bytes cut]` with a 20-digit N.
const CUT_MARKER_MAX: usize = 40;
/// The most bytes of a copied line's text; with the prefix, the cut marker and the newline a
/// line stays at or under [`ECHO_WRITE_MAX`].
pub(super) const ECHO_LINE_MAX: usize = ECHO_WRITE_MAX - ECHO_PREFIX.len() - CUT_MARKER_MAX - 1;
/// The most bytes of copied lines waiting to be printed; more is dropped.
pub(super) const ECHO_QUEUE_MAX: usize = 1024 * 1024;
/// How long [`Echo::finish`] waits for the printer to write what is left.
pub(super) const ECHO_FLUSH_GRACE: Duration = Duration::from_secs(2);
/// How long the printer lets a small queue fill after it wakes, so a command that prints many
/// short lines costs a write per batch and not one per line.
pub(super) const ECHO_COALESCE: Duration = Duration::from_millis(2);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct Queue {
    /// Whole lines, each ending in `\n`, and whether it is a copied one.
    lines: VecDeque<(Vec<u8>, bool)>,
    /// The bytes of the copied lines in `lines`.
    copied_bytes: usize,
    /// Copied lines dropped since the last notice, and their bytes.
    dropped_lines: u64,
    dropped_bytes: u64,
    /// A copied line was queued.
    copied_any: bool,
    /// No more lines come; the printer ends once `lines` is empty.
    closed: bool,
}

impl Queue {
    /// Queue the notice of dropped output, if any was.
    fn notice(&mut self) {
        if self.dropped_lines == 0 {
            return;
        }
        let line = format!(
            "{ECHO_PREFIX}[verify: {} lines ({:.1} MiB) of output not shown here]\n",
            self.dropped_lines,
            self.dropped_bytes as f64 / (1024.0 * 1024.0)
        );
        self.lines.push_back((line.into_bytes(), false));
        self.dropped_lines = 0;
        self.dropped_bytes = 0;
    }
}

struct Shared {
    queue: Mutex<Queue>,
    ready: Condvar,
}

impl Shared {
    /// Queue one of verify's own lines, never dropped.
    fn own(&self, line: Vec<u8>) {
        let mut q = lock(&self.queue);
        // Read before `notice()`, which can fill an empty queue itself.
        let was_empty = q.lines.is_empty();
        q.notice();
        q.lines.push_back((line, false));
        drop(q);
        if was_empty {
            self.ready.notify_one();
        }
    }

    /// Queue a copied line, or drop and count it when the queue is full.
    fn copied(&self, line: Vec<u8>) {
        let mut q = lock(&self.queue);
        if q.closed {
            return;
        }
        if q.copied_bytes + line.len() > ECHO_QUEUE_MAX {
            q.dropped_lines += 1;
            q.dropped_bytes += line.len() as u64;
            return;
        }
        // The printer only waits on an empty queue, so only the first line needs to wake it.
        let was_empty = q.lines.is_empty();
        q.notice();
        q.copied_bytes += line.len();
        q.copied_any = true;
        q.lines.push_back((line, true));
        drop(q);
        if was_empty {
            self.ready.notify_one();
        }
    }
}

/// Write the queue's lines to `sink` until it is closed and empty.
fn print(shared: &Shared, mut sink: Box<dyn Write + Send>) {
    let mut batch: Vec<u8> = Vec::with_capacity(ECHO_WRITE_MAX);
    loop {
        {
            let mut q = lock(&shared.queue);
            while q.lines.is_empty() && !q.closed {
                q = shared.ready.wait(q).unwrap_or_else(PoisonError::into_inner);
            }
            if q.lines.is_empty() {
                return;
            }
            // Let a small queue fill, so the write is a batch.
            if !q.closed && q.copied_bytes < ECHO_WRITE_MAX {
                drop(q);
                thread::sleep(ECHO_COALESCE);
                q = lock(&shared.queue);
            }
            batch.clear();
            while let Some((line, _)) = q.lines.front() {
                if !batch.is_empty() && batch.len() + line.len() > ECHO_WRITE_MAX {
                    break;
                }
                let (line, copied) = q.lines.pop_front().expect("a front line");
                if copied {
                    q.copied_bytes -= line.len();
                }
                batch.extend_from_slice(&line);
            }
        }
        // A failed write is ignored, as the progress lines' are: the copy never changes the
        // result.
        let _ = sink.write_all(&batch).and_then(|()| sink.flush());
    }
}

/// The printer of the copied output.
pub(super) struct Echo {
    shared: Arc<Shared>,
    /// The printer thread and its signal that it ended; `None` after [`Echo::finish`].
    printer: Option<(thread::JoinHandle<()>, mpsc::Receiver<()>)>,
}

impl Echo {
    pub(super) fn new(sink: Box<dyn Write + Send>) -> Echo {
        let shared = Arc::new(Shared {
            queue: Mutex::default(),
            ready: Condvar::new(),
        });
        let (tx, rx) = mpsc::channel();
        let for_printer = Arc::clone(&shared);
        let handle = thread::spawn(move || {
            print(&for_printer, sink);
            let _ = tx.send(());
        });
        Echo {
            shared,
            printer: Some((handle, rx)),
        }
    }

    /// Print one of verify's own lines; `line` gets its `\n`.
    pub(super) fn line(&self, line: &str) {
        let mut bytes = line.as_bytes().to_vec();
        bytes.push(b'\n');
        self.shared.own(bytes);
    }

    /// A feed for the next command.
    pub(super) fn feed(&self) -> EchoFeed {
        EchoFeed {
            shared: Some(Arc::clone(&self.shared)),
            closed: Arc::default(),
            line: Vec::new(),
            cut: 0,
        }
    }

    /// Whether any of a command's lines was copied (or dropped).
    pub(super) fn copied_any(&self) -> bool {
        let q = lock(&self.shared.queue);
        q.copied_any || q.dropped_lines > 0
    }

    /// The bytes of copied lines waiting to be printed.
    #[cfg(test)]
    pub(super) fn queued_copied_bytes(&self) -> usize {
        lock(&self.shared.queue).copied_bytes
    }

    /// Print what is left and end the printer, waiting at most [`ECHO_FLUSH_GRACE`]: a stuck
    /// stderr never holds verify up (the thread is then left behind, in a process about to end).
    /// Idempotent.
    pub(super) fn finish(&mut self) {
        let Some((handle, done)) = self.printer.take() else {
            return;
        };
        {
            let mut q = lock(&self.shared.queue);
            q.notice();
            q.closed = true;
        }
        self.shared.ready.notify_all();
        if done.recv_timeout(ECHO_FLUSH_GRACE).is_ok() {
            let _ = handle.join();
        }
    }
}

impl Drop for Echo {
    fn drop(&mut self) {
        self.finish();
    }
}

/// One stream of one command, as it goes to the [`Echo`]. [`EchoFeed::stream`] gives the
/// command's other stream; both close together.
pub(super) struct EchoFeed {
    /// `None` copies nothing.
    shared: Option<Arc<Shared>>,
    closed: Arc<AtomicBool>,
    /// The line so far, at most [`ECHO_LINE_MAX`] bytes.
    line: Vec<u8>,
    /// The bytes of the line past `line`.
    cut: usize,
}

impl EchoFeed {
    /// A feed that copies nothing.
    pub(super) fn none() -> EchoFeed {
        EchoFeed {
            shared: None,
            closed: Arc::default(),
            line: Vec::new(),
            cut: 0,
        }
    }

    /// A feed for another stream of the same command, closed with this one.
    pub(super) fn stream(&self) -> EchoFeed {
        EchoFeed {
            shared: self.shared.clone(),
            closed: Arc::clone(&self.closed),
            line: Vec::new(),
            cut: 0,
        }
    }

    /// The command ended: nothing more of it is copied.
    pub(super) fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    fn is_closed(&self) -> bool {
        self.shared.is_none() || self.closed.load(Ordering::SeqCst)
    }

    /// The next chunk of the stream.
    pub(super) fn push(&mut self, chunk: &[u8]) {
        if self.is_closed() {
            return;
        }
        for part in chunk.split_inclusive(|b| *b == b'\n') {
            let (text, ended) = match part.strip_suffix(b"\n") {
                Some(text) => (text, true),
                None => (part, false),
            };
            let room = ECHO_LINE_MAX.saturating_sub(self.line.len());
            let take = text.len().min(room);
            self.line.extend_from_slice(&text[..take]);
            self.cut += text.len() - take;
            if ended {
                self.emit();
            }
        }
    }

    /// The stream ended: a last line without a newline is copied too.
    pub(super) fn end(&mut self) {
        if !self.is_closed() && (!self.line.is_empty() || self.cut > 0) {
            self.emit();
        }
    }

    fn emit(&mut self) {
        let raw = std::mem::take(&mut self.line);
        let cut = std::mem::take(&mut self.cut);
        if let Some(shared) = &self.shared {
            shared.copied(echo_line(&raw, cut));
        }
    }
}

/// The printed form of a line of output `raw` (without its `\n`) of which `cut` more bytes were
/// dropped: [`ECHO_PREFIX`], the text with invalid UTF-8 replaced, cut to [`ECHO_LINE_MAX`]
/// bytes at a character boundary, a cut marker, `\n`.
pub(super) fn echo_line(raw: &[u8], mut cut: usize) -> Vec<u8> {
    let raw = if cut == 0 {
        raw.strip_suffix(b"\r").unwrap_or(raw)
    } else {
        raw
    };
    let text = String::from_utf8_lossy(raw);
    let mut end = text.len().min(ECHO_LINE_MAX);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    // A replaced byte takes three: count what isn't shown in the line's own bytes.
    let shown = match &text {
        std::borrow::Cow::Borrowed(_) => end,
        std::borrow::Cow::Owned(_) => raw_len_of(&text[..end], raw),
    };
    cut += raw.len() - shown;
    let mut out = Vec::with_capacity(ECHO_PREFIX.len() + end + CUT_MARKER_MAX + 1);
    out.extend_from_slice(ECHO_PREFIX.as_bytes());
    out.extend_from_slice(&text.as_bytes()[..end]);
    if cut > 0 {
        out.extend_from_slice(format!(" [… {cut} bytes cut]").as_bytes());
    }
    out.push(b'\n');
    out
}

/// How many bytes of `raw`, which isn't valid UTF-8, the start `shown` of its lossy text
/// stands for.
fn raw_len_of(shown: &str, raw: &[u8]) -> usize {
    // Walk `raw` as from_utf8_lossy does, until `shown` is used up.
    let mut used = 0usize;
    let mut at = 0usize;
    for chunk in raw.utf8_chunks() {
        let valid = chunk.valid();
        if used + valid.len() > shown.len() {
            return at + (shown.len() - used);
        }
        used += valid.len();
        at += valid.len();
        if !chunk.invalid().is_empty() {
            if used + '\u{FFFD}'.len_utf8() > shown.len() {
                return at;
            }
            used += '\u{FFFD}'.len_utf8();
            at += chunk.invalid().len();
        }
    }
    at
}

#[cfg(test)]
mod tests;
