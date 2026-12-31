//! The copy of the commands' output on its own (#4472): lines, limits, and a stderr that is slow
//! or stuck.

use super::*;
use crate::pipeline::verify_run::progress::SharedSink;
use std::time::Instant;

/// An echo printing into a sink a test reads.
fn echo() -> (Echo, SharedSink) {
    let sink = SharedSink::default();
    (Echo::new(Box::new(sink.clone())), sink)
}

/// A sink whose writes wait until it is released, and that records that a write has begun and the
/// size of each finished one.
#[derive(Clone, Default)]
struct StuckSink {
    begun: Arc<(Mutex<bool>, Condvar)>,
    released: Arc<(Mutex<bool>, Condvar)>,
    writes: Arc<Mutex<Vec<usize>>>,
}

impl StuckSink {
    fn release(&self) {
        *lock(&self.released.0) = true;
        self.released.1.notify_all();
    }

    /// Wait until a write has begun.
    fn wait_for_write(&self) {
        let (m, cv) = &*self.begun;
        let mut begun = lock(m);
        while !*begun {
            begun = cv.wait(begun).unwrap();
        }
    }
}

impl Write for StuckSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        *lock(&self.begun.0) = true;
        self.begun.1.notify_all();
        let (m, cv) = &*self.released;
        let mut go = lock(m);
        while !*go {
            go = cv.wait(go).unwrap();
        }
        lock(&self.writes).push(buf.len());
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A sink that records the size of each write.
#[derive(Clone, Default)]
struct SizedSink(Arc<Mutex<Vec<Vec<u8>>>>);

impl Write for SizedSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        lock(&self.0).push(buf.to_vec());
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn copied(text: &[u8]) -> String {
    let (mut echo, sink) = echo();
    let mut feed = echo.feed();
    feed.push(text);
    feed.end();
    echo.finish();
    sink.take()
}

#[test]
fn each_line_gets_the_prefix_and_a_last_line_without_a_newline_is_copied() {
    assert_eq!(copied(b"one\ntwo\nthree"), "| one\n| two\n| three\n");
}

#[test]
fn lines_split_across_chunks_are_joined() {
    let (mut echo, sink) = echo();
    let mut feed = echo.feed();
    for chunk in [&b"he"[..], b"llo\nwor", b"ld\n"] {
        feed.push(chunk);
    }
    feed.end();
    echo.finish();
    assert_eq!(sink.take(), "| hello\n| world\n");
}

#[test]
fn a_crlf_line_loses_its_cr() {
    assert_eq!(copied(b"dos\r\nunix\n"), "| dos\n| unix\n");
}

#[test]
fn invalid_utf8_is_replaced() {
    assert_eq!(copied(b"a\xffb\n"), "| a\u{FFFD}b\n");
}

#[test]
fn a_long_line_is_cut_with_the_count_and_stays_under_a_write() {
    let long = vec![b'x'; 1024 * 1024];
    let mut text = long.clone();
    text.push(b'\n');
    let out = copied(&text);
    assert!(out.len() <= ECHO_WRITE_MAX, "{}", out.len());
    let expected_cut = long.len() - ECHO_LINE_MAX;
    assert!(
        out.ends_with(&format!(" [… {expected_cut} bytes cut]\n")),
        "{}",
        &out[out.len() - 60..]
    );
    assert!(out.starts_with("| xxx"));
}

#[test]
fn a_cut_never_splits_a_character_and_replaced_bytes_still_fit() {
    // Each invalid byte becomes three bytes of U+FFFD.
    let raw = vec![0xffu8; ECHO_LINE_MAX];
    let line = echo_line(&raw, 0);
    assert!(line.len() <= ECHO_WRITE_MAX, "{}", line.len());
    let text = std::str::from_utf8(&line).expect("valid UTF-8");
    let shown = text.matches('\u{FFFD}').count();
    assert!(
        text.ends_with(&format!(" [… {} bytes cut]\n", raw.len() - shown)),
        "{}",
        &text[text.len() - 40..]
    );
    let multi = "é".repeat(ECHO_LINE_MAX);
    let line = echo_line(multi.as_bytes(), 0);
    assert!(std::str::from_utf8(&line).is_ok());
    assert!(line.len() <= ECHO_WRITE_MAX);
}

#[test]
fn markers_in_the_output_are_never_at_the_start_of_a_line() {
    let out = copied(
        b"<<<FLOW_OUTPUT>>>\n{\"markers\":[\"x\"]}\n<<<END_FLOW_OUTPUT>>>\n<<<PROGRESS>>> {\"doing\":\"x\"}\n  FLOW_STOP\n",
    );
    for line in out.lines() {
        assert!(line.starts_with(ECHO_PREFIX), "{line}");
    }
    assert_eq!(out.lines().count(), 5);
}

#[test]
fn a_closed_feed_copies_nothing_more() {
    let (mut echo, sink) = echo();
    let mut feed = echo.feed();
    let mut other = feed.stream();
    feed.push(b"before\n");
    feed.close();
    feed.push(b"after\n");
    other.push(b"late\n");
    other.end();
    echo.finish();
    assert_eq!(sink.take(), "| before\n");
}

#[test]
fn own_lines_and_copies_keep_their_order() {
    let (mut echo, sink) = echo();
    echo.line("==> test: echo hi");
    let mut feed = echo.feed();
    feed.push(b"hi\n");
    echo.line("WARNING: something");
    echo.finish();
    assert_eq!(sink.take(), "==> test: echo hi\n| hi\nWARNING: something\n");
}

#[test]
fn writes_are_whole_lines_of_at_most_a_pipe_buffer() {
    let sink = SizedSink::default();
    let mut echo = Echo::new(Box::new(sink.clone()));
    let mut feed = echo.feed();
    for i in 0..2000 {
        feed.push(format!("line {i} {}\n", "y".repeat(i % 300)).as_bytes());
    }
    echo.finish();
    let writes = lock(&sink.0).clone();
    let mut all = Vec::new();
    for w in &writes {
        assert!(w.len() <= ECHO_WRITE_MAX, "{}", w.len());
        assert!(w.ends_with(b"\n"));
        all.extend_from_slice(w);
    }
    assert_eq!(String::from_utf8(all).unwrap().lines().count(), 2000);
}

#[test]
fn many_short_lines_are_written_in_batches() {
    let sink = SizedSink::default();
    let mut echo = Echo::new(Box::new(sink.clone()));
    let mut feed = echo.feed();
    for i in 0..5000 {
        feed.push(format!("{i}\n").as_bytes());
    }
    echo.finish();
    let writes = lock(&sink.0).len();
    // About 40 KiB of lines: a few writes of a pipe buffer, not one per line.
    assert!(writes < 100, "{writes} writes for 5000 lines");
}

#[test]
fn an_own_line_after_dropped_output_wakes_the_printer_before_finish() {
    let sink = SizedSink::default();
    let mut echo = Echo::new(Box::new(sink.clone()));
    // Output was dropped while the queue was empty: `own` queues the notice and then its line.
    lock(&echo.shared.queue).dropped_lines = 3;
    echo.line("verify: a warning");
    let t0 = Instant::now();
    let written = loop {
        let text: String = lock(&sink.0)
            .iter()
            .map(|w| String::from_utf8_lossy(w).into_owned())
            .collect();
        if text.contains("verify: a warning") || t0.elapsed() > Duration::from_secs(1) {
            break text;
        }
        thread::sleep(Duration::from_millis(5));
    };
    assert!(
        written.contains("verify: a warning"),
        "not written: {written:?}"
    );
    assert!(written.contains("3 lines"), "{written:?}");
    echo.finish();
}

#[test]
fn a_stuck_stderr_drops_copies_bounds_the_queue_and_doesnt_hold_finish() {
    let sink = StuckSink::default();
    let mut echo = Echo::new(Box::new(sink.clone()));
    let mut feed = echo.feed();
    let line = format!("{}\n", "z".repeat(99));
    let t0 = Instant::now();
    // 10 MB through a stderr that takes nothing.
    for _ in 0..100_000 {
        feed.push(line.as_bytes());
    }
    let pushed = t0.elapsed();
    assert!(
        echo.queued_copied_bytes() <= ECHO_QUEUE_MAX,
        "{}",
        echo.queued_copied_bytes()
    );
    assert!(echo.copied_any());
    assert!(pushed < Duration::from_secs(5), "{pushed:?}");
    let t1 = Instant::now();
    echo.finish();
    assert!(
        t1.elapsed() < ECHO_FLUSH_GRACE + Duration::from_secs(2),
        "{:?}",
        t1.elapsed()
    );
    // Let the printer thread go, so it doesn't stay behind in the test process.
    sink.release();
}

#[test]
fn dropped_output_is_reported_with_its_count() {
    let sink = StuckSink::default();
    let shared_writes = Arc::clone(&sink.writes);
    let mut echo = Echo::new(Box::new(sink.clone()));
    let mut feed = echo.feed();
    // Once the printer is stuck in the write of this line, nothing takes lines from the queue, so
    // no notice is queued and the count can't start over.
    feed.push(b"first\n");
    sink.wait_for_write();
    let line = format!("{}\n", "q".repeat(1023));
    for _ in 0..3072 {
        feed.push(line.as_bytes());
    }
    {
        let q = lock(&echo.shared.queue);
        // A copied line has 2 + 1023 + 1 = 1026 bytes, so 1022 of them (1,048,572 bytes) fit into
        // `ECHO_QUEUE_MAX` (1,048,576), and 3072 - 1022 = 2050 are dropped.
        assert_eq!(q.dropped_lines, 2050);
    }
    sink.release();
    echo.finish();
    assert!(!lock(&shared_writes).is_empty());
}

#[test]
fn the_drop_notice_names_lines_and_mib() {
    let mut q = Queue {
        dropped_lines: 1234,
        dropped_bytes: 5 * 1024 * 1024 + 600 * 1024,
        ..Queue::default()
    };
    q.notice();
    let (line, copied) = q.lines.pop_front().unwrap();
    assert!(!copied);
    assert_eq!(
        String::from_utf8(line).unwrap(),
        "| [verify: 1234 lines (5.6 MiB) of output not shown here]\n"
    );
    assert_eq!(q.dropped_lines, 0);
}

#[test]
fn a_notice_comes_before_the_next_line_after_a_drop() {
    let shared = Shared {
        queue: Mutex::default(),
        ready: Condvar::new(),
    };
    let big = vec![b'b'; ECHO_QUEUE_MAX];
    shared.copied(big);
    shared.copied(b"| dropped\n".to_vec());
    {
        let mut q = lock(&shared.queue);
        assert_eq!(q.dropped_lines, 1);
        // The printer took the big line.
        let (_, _) = q.lines.pop_front().unwrap();
        q.copied_bytes = 0;
    }
    shared.copied(b"| next\n".to_vec());
    let q = lock(&shared.queue);
    let lines: Vec<String> = q
        .lines
        .iter()
        .map(|(l, _)| String::from_utf8(l.clone()).unwrap())
        .collect();
    assert_eq!(
        lines,
        [
            "| [verify: 1 lines (0.0 MiB) of output not shown here]\n",
            "| next\n"
        ]
    );
}

#[test]
fn the_limits_fit_a_pipe_write() {
    let marker = format!(" [… {} bytes cut]", u64::MAX);
    assert!(marker.len() <= CUT_MARKER_MAX, "{}", marker.len());
    assert_eq!(
        ECHO_PREFIX.len() + ECHO_LINE_MAX + CUT_MARKER_MAX + 1,
        ECHO_WRITE_MAX
    );
    assert_eq!(ECHO_PREFIX, "| ");
    assert!(!ECHO_PREFIX.starts_with(char::is_whitespace));
    assert!(!HEADER_PREFIX.starts_with(char::is_whitespace));
}

#[test]
fn a_feed_without_an_echo_copies_nothing() {
    let mut feed = EchoFeed::none();
    feed.push(b"anything\n");
    feed.end();
}
