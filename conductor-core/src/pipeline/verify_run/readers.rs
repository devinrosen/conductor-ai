//! Reading a command's spooled output (#4114): ports of verify.sh's and lib-test-when.sh's
//! `error_sig`, `first_errors`, `leaky_tests`, `name_leaky`, `nextest_failing`, `cmd_errors` and
//! `tw_failing_tests`, with each shell rule kept next to its regex.
//!
//! A log is read line by line from its file, never whole: each line is decoded with
//! `from_utf8_lossy` (invalid UTF-8 becomes U+FFFD), stripped of ANSI colour and other escape
//! sequences ([`strip_ansi`]), and cut to [`MAX_LINE_CHARS`]. Every function below keeps at most
//! a bounded number of lines, so a 64 MiB spool of short lines costs little memory.
//!
//! Shell text rules kept for parity: `$(...)` drops trailing newlines ([`join_trim`]), `grep -A`
//! prints `--` between groups of lines that don't touch ([`grep_after`]), `head`/`tail` count
//! the separators as lines, and `sort -u` is byte order here (verify's `failures` were always
//! re-sorted by jq's `unique`, which is codepoint order, the same thing for UTF-8).

use std::collections::{BTreeSet, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::OnceLock;

use regex_lite::Regex;

use crate::pipeline::verify_config::ReaderKind;

/// The longest line kept, in characters; the rest of a longer line is dropped.
pub const MAX_LINE_CHARS: usize = 8192;

macro_rules! re {
    ($name:ident, $pat:expr) => {
        fn $name() -> &'static Regex {
            static R: OnceLock<Regex> = OnceLock::new();
            R.get_or_init(|| Regex::new($pat).expect("a valid regex"))
        }
    };
}

// error_sig / first_errors: `^error(\[E[0-9]+\])?:`
re!(re_error, r"^error(\[E[0-9]+\])?:");
// error_sig: the summary lines it leaves out.
re!(
    re_error_summary,
    r"^error: (could not compile|aborting due to)"
);
// error_sig: `hdr != "" && /^[[:space:]]*-->/ { sub(/^[[:space:]]*--> */, "") ... }`
re!(re_arrow, r"^\s*-->");
re!(re_arrow_strip, r"^\s*--> *");
// leaky_tests: `grep -E '^\s*LEAK(-FAIL)? \['`
re!(re_leak, r"^\s*LEAK(-FAIL)? \[");
// leaky_tests: `sed -E 's/^[[:space:]]*[A-Z-]+ \[[^]]*\][[:space:]]*(\([0-9]+\/[0-9]+\)[[:space:]]*)?//'`
re!(
    re_leak_strip,
    r"^\s*[A-Z-]+ \[[^\]]*\]\s*(\([0-9]+/[0-9]+\)\s*)?"
);
// verify.sh: `grep -E '^\s*Summary \[' | tail -n 1 | sed -E 's/^[[:space:]]*Summary \[[^]]*\][[:space:]]*//'`
re!(re_summary, r"^\s*Summary \[");
re!(re_summary_strip, r"^\s*Summary \[[^\]]*\]\s*");
// nextest_failing: `^[[:space:]]*(FAIL|FAIL [+] LEAK|LEAK-FAIL|TIMEOUT|XFAIL|SIG[A-Z0-9]+|ABORT SIG [0-9]+|ABORT) \[[^]]*\][[:space:]]*(\([[:space:]]*[0-9]+\/[0-9]+\)[[:space:]]*)?`
// (the longer alternatives first: sed takes the longest match, regex_lite the first)
re!(
    re_nextest_status,
    r"^\s*(FAIL \+ LEAK|LEAK-FAIL|FAIL|TIMEOUT|XFAIL|ABORT SIG [0-9]+|ABORT|SIG[A-Z0-9]+) \[[^\]]*\]\s*(\(\s*[0-9]+/[0-9]+\)\s*)?"
);
// verify.sh: `grep -E "panicked at|assertion .* failed|left: |right: "`
re!(re_panic, r"panicked at|assertion .* failed|left: |right: ");
// cmd_errors: `grep -iE '(^|[^a-z])(error|fail(ed|ure)?)[: ]'`
re!(re_cmd_error, r"(?i)(^|[^a-z])(error|fail(ed|ure)?)[: ]");
// tw_failing_tests, XCTest: `s/.*Test [Cc]ase '-\[([^]]+)\]' failed.*/\1/p`
re!(re_xctest, r"^.*Test [Cc]ase '-\[([^\]]+)\]' failed.*$");
// Swift Testing: `s/.*✘ Test ([^ ].*\)) (failed|recorded).*/\1/p`
re!(re_swift, r"^.*✘ Test ([^ ].*\)) (failed|recorded).*$");
// cargo test (libtest): `s/^test ([^ ]+) \.\.\. FAILED.*/\1/p`
re!(re_libtest, r"^test ([^ ]+) \.\.\. FAILED.*$");
// pytest: `s/^FAILED ([^ ]+::[^ ]+).*/\1/p`
re!(re_pytest, r"^FAILED ([^ ]+::[^ ]+).*$");
// jest/vitest: `s/^[[:space:]]*(✕|×) (.+[^ ])( \([0-9.]+ ?m?s\))?$/\2/p`, then the time cut
re!(re_jest, r"^\s*(✕|×) (.+[^ ])( \([0-9.]+ ?m?s\))?$");
re!(re_jest_time, r" \([0-9.]+ ?m?s\)$");
// jest/vitest: `s/^[[:space:]]*● (.+ › .+[^ ])[[:space:]]*$/\1/p`
re!(re_jest_suite, r"^\s*● (.+ › .+[^ ])\s*$");
// validate: `grep -E '^(FAIL|\s*✗)'`
re!(re_validate_fail, r"^(FAIL|\s*✗)");
// script tests: `grep -E '^passed: [0-9]+, failed: [0-9]+$'`
re!(re_script_summary, r"^passed: [0-9]+, failed: [0-9]+$");
// script tests: `grep -E '^FAIL  '`, `sed -E 's/^FAIL  +//'`
re!(re_script_fail, r"^FAIL  ");
re!(re_script_fail_strip, r"^FAIL  +");

/// `s` without ANSI escape sequences: CSI (`ESC [ … final`), OSC (`ESC ] … BEL` or `ESC \`)
/// and two-character escapes.
pub fn strip_ansi(s: &str) -> String {
    if !s.contains('\u{1b}') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('[') => {
                // Parameters and intermediates, then one final byte in @..~.
                for d in it.by_ref() {
                    if ('@'..='~').contains(&d) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(d) = it.next() {
                    if d == '\u{7}' {
                        break;
                    }
                    if d == '\u{1b}' && it.peek() == Some(&'\\') {
                        it.next();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// One line of a log as the readers see it: lossy UTF-8, no escapes, at most
/// [`MAX_LINE_CHARS`] characters, without its `\n` (and a `\r` before it).
pub(super) fn clean_line(raw: &[u8]) -> String {
    let raw = raw.strip_suffix(b"\n").unwrap_or(raw);
    let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
    let s = strip_ansi(&String::from_utf8_lossy(raw));
    // A string has at least as many bytes as characters, so a short one needs no count.
    if s.len() > MAX_LINE_CHARS && s.chars().count() > MAX_LINE_CHARS {
        s.chars().take(MAX_LINE_CHARS).collect()
    } else {
        s
    }
}

/// The lines of the log at `path`, streamed; none when it can't be read.
pub fn lines(path: &Path) -> impl Iterator<Item = String> {
    lines_from(File::open(path).ok().map(BufReader::new))
}

/// The cleaned lines of `reader`, streamed; none without one.
fn lines_from<R: BufRead>(mut reader: Option<R>) -> impl Iterator<Item = String> {
    let mut buf: Vec<u8> = Vec::new();
    std::iter::from_fn(move || {
        let r = reader.as_mut()?;
        buf.clear();
        match r.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(clean_line(&buf)),
        }
    })
}

/// `lines` joined with `\n`, trailing newlines dropped, as `$(...)` gives them.
pub fn join_trim(lines: &[String]) -> String {
    lines.join("\n").trim_end_matches('\n').to_string()
}

/// `head -n n`.
pub fn head(path: &Path, n: usize) -> Vec<String> {
    lines(path).take(n).collect()
}

// Collectors (#4695): each reader below takes one cleaned line at a time, so one pass over a
// log can feed them all. Before a regex runs, a line passes a cheap test ([`Pre`]): a prefix, a
// character or a word the regex can't match without. The test only saves the regex's work; a
// line that fails it still counts for line numbers, `grep -A` context and `tail`.

/// A condition a line must meet for a regex to match it.
type Pre = fn(&str) -> bool;

/// The shortest line, in bytes, any regex of [`read_failure`] can match: `-->`. A shorter one
/// (an empty line, a lone `y`) only counts for line numbers, `-A` context and `tail`.
const MIN_MATCH_BYTES: usize = 3;

fn any_line(_: &str) -> bool {
    true
}

/// `re_error` and `re_error_summary` start with `error`.
fn may_be_error(l: &str) -> bool {
    l.starts_with("error")
}

/// Each alternative of `re_panic` has its literal.
fn may_be_panic(l: &str) -> bool {
    l.contains("panicked at")
        || l.contains("assertion ")
        || l.contains("left: ")
        || l.contains("right: ")
}

/// `re_cmd_error` ignores case: an ASCII line needs `error` or `fail` in some case. A line that
/// isn't ASCII always goes to the regex, so its case folding is never second-guessed.
fn may_be_cmd_error(l: &str) -> bool {
    if !l.is_ascii() {
        return true;
    }
    let b = l.as_bytes();
    b.windows(4).any(|w| w.eq_ignore_ascii_case(b"fail"))
        || b.windows(5).any(|w| w.eq_ignore_ascii_case(b"error"))
}

/// Every status of `re_nextest_status` starts with a capital letter, after any whitespace, and
/// is followed by ` [`.
fn may_be_nextest_status(l: &str) -> bool {
    l.trim_start().starts_with(|c: char| c.is_ascii_uppercase()) && l.contains(" [")
}

/// `re_validate_fail`: `FAIL` at the start, or a `✗`.
fn may_be_validate_fail(l: &str) -> bool {
    l.starts_with("FAIL") || l.contains('✗')
}

/// `re_script_fail`: `FAIL  ` at the start.
fn may_be_script_fail(l: &str) -> bool {
    l.starts_with("FAIL  ")
}

/// `grep -E <re> | head -n max`, a line at a time.
struct Grep<'r> {
    re: &'r Regex,
    pre: Pre,
    max: usize,
    out: Vec<String>,
}

impl<'r> Grep<'r> {
    fn new(re: &'r Regex, pre: Pre, max: usize) -> Self {
        Grep {
            re,
            pre,
            max,
            out: Vec::new(),
        }
    }

    fn full(&self) -> bool {
        self.out.len() >= self.max
    }

    fn feed(&mut self, l: &str) {
        if !self.full() && (self.pre)(l) && self.re.is_match(l) {
            self.out.push(l.to_string());
        }
    }

    fn finish(self) -> Vec<String> {
        self.out
    }
}

/// `grep -E -A<after> <re> | head -n <max>`, a line at a time; once `max` lines are out it
/// takes no more.
struct GrepAfter<'r> {
    re: &'r Regex,
    pre: Pre,
    after: usize,
    max: usize,
    out: Vec<String>,
    last_printed: Option<usize>,
    left: usize,
}

impl<'r> GrepAfter<'r> {
    fn new(re: &'r Regex, pre: Pre, after: usize, max: usize) -> Self {
        GrepAfter {
            re,
            pre,
            after,
            max,
            out: Vec::new(),
            last_printed: None,
            left: 0,
        }
    }

    fn full(&self) -> bool {
        self.out.len() >= self.max
    }

    /// Line `i` (from 0) of the log.
    fn feed(&mut self, i: usize, l: &str) {
        if self.full() {
            return;
        }
        let hit = (self.pre)(l) && self.re.is_match(l);
        if hit || self.left > 0 {
            if let Some(p) = self.last_printed {
                if p + 1 != i {
                    self.out.push("--".to_string());
                    if self.full() {
                        return;
                    }
                }
            }
            self.out.push(l.to_string());
            self.last_printed = Some(i);
            self.left = if hit { self.after } else { self.left - 1 };
        }
    }

    fn finish(mut self) -> Vec<String> {
        self.out.truncate(self.max);
        self.out
    }
}

/// `tail -n n`, a line at a time.
struct Tail {
    n: usize,
    q: VecDeque<String>,
}

impl Tail {
    fn new(n: usize) -> Self {
        Tail {
            n,
            q: VecDeque::with_capacity(n + 1),
        }
    }

    fn feed(&mut self, l: String) {
        if self.n == 0 {
            return;
        }
        if self.q.len() == self.n {
            self.q.pop_front();
        }
        self.q.push_back(l);
    }

    fn finish(self) -> Vec<String> {
        self.q.into_iter().collect()
    }
}

/// error_sig, a line at a time.
#[derive(Default)]
struct ErrorSig {
    out: BTreeSet<String>,
    hdr: String,
}

impl ErrorSig {
    fn feed(&mut self, l: &str) {
        if may_be_error(l) && re_error().is_match(l) {
            if !self.hdr.is_empty() {
                self.out.insert(std::mem::take(&mut self.hdr));
            }
            if re_error_summary().is_match(l) {
                self.hdr.clear();
                return;
            }
            self.hdr = l.to_string();
            return;
        }
        if !self.hdr.is_empty() && l.contains("-->") && re_arrow().is_match(l) {
            let loc = re_arrow_strip().replace(l, "");
            let entry = format!("{} @ {loc}", self.hdr);
            self.out.insert(entry);
            self.hdr.clear();
        }
    }

    fn finish(mut self) -> Vec<String> {
        if !self.hdr.is_empty() {
            self.out.insert(self.hdr);
        }
        self.out.into_iter().collect()
    }
}

/// nextest_failing, a line at a time.
#[derive(Default)]
struct NextestFailing {
    set: BTreeSet<String>,
}

impl NextestFailing {
    fn feed(&mut self, l: &str) {
        if !may_be_nextest_status(l) {
            return;
        }
        let Some(c) = re_nextest_status().captures(l) else {
            return;
        };
        let status = c.get(1).map_or("", |m| m.as_str());
        let rest = l[c.get(0).expect("group 0").end()..]
            .trim_end_matches(|ch: char| ch.is_ascii_whitespace())
            .to_string();
        let entry = match status {
            "FAIL" | "FAIL + LEAK" | "LEAK-FAIL" => rest,
            "TIMEOUT" => format!("{rest} (timed out)"),
            "XFAIL" => format!("{rest} (could not execute)"),
            "ABORT" => format!("{rest} (aborted)"),
            s if s.starts_with("ABORT SIG ") => {
                format!("{rest} (signal {})", &s["ABORT SIG ".len()..])
            }
            s => format!("{rest} ({s})"),
        };
        self.set.insert(entry);
    }

    fn finish(self) -> Vec<String> {
        self.set.into_iter().collect()
    }
}

/// The per-line part of tw_failing_tests: the names XCTest, Swift Testing, libtest, pytest and
/// jest/vitest printed. nextest's are added in [`RunnerTests::finish`].
#[derive(Default)]
struct RunnerTests {
    set: BTreeSet<String>,
}

impl RunnerTests {
    fn add(&mut self, s: &str) {
        let t = s.trim_end_matches(|c: char| c.is_ascii_whitespace());
        if !t.is_empty() {
            self.set.insert(t.to_string());
        }
    }

    fn feed(&mut self, l: &str) {
        // Each runner's literal first: XCTest `Test [Cc]ase '-[`, Swift Testing `✘`, libtest
        // `test ` and pytest `FAILED ` at the start.
        let runners: [(bool, &Regex); 4] = [
            (l.contains("ase '-["), re_xctest()),
            (l.contains('✘'), re_swift()),
            (l.starts_with("test "), re_libtest()),
            (l.starts_with("FAILED "), re_pytest()),
        ];
        for (may, re) in runners {
            if !may {
                continue;
            }
            if let Some(c) = re.captures(l) {
                self.add(&c[1]);
            }
        }
        if l.contains('✕') || l.contains('×') {
            if let Some(c) = re_jest().captures(l) {
                let name = re_jest_time().replace(&c[2], "").into_owned();
                self.add(&name);
            }
        }
        if l.contains('●') {
            if let Some(c) = re_jest_suite().captures(l) {
                self.add(&c[1]);
            }
        }
    }

    /// With nextest's failing tests added: sorted, unique, at most 20.
    fn finish(mut self, nextest: &[String]) -> Vec<String> {
        for t in nextest {
            self.add(t);
        }
        self.set.into_iter().take(20).collect()
    }
}

/// `tail -n n`.
pub fn tail(path: &Path, n: usize) -> Vec<String> {
    if n == 0 {
        return Vec::new();
    }
    let mut t = Tail::new(n);
    for l in lines(path) {
        t.feed(l);
    }
    t.finish()
}

/// `grep -E -A<after> <re> | head -n <max>`: each matching line and up to `after` lines after
/// it, with a `--` line between groups that don't touch.
pub fn grep_after(path: &Path, re: &Regex, after: usize, max: usize) -> Vec<String> {
    grep_after_with(path, re, any_line, after, max)
}

fn grep_after_with(path: &Path, re: &Regex, pre: Pre, after: usize, max: usize) -> Vec<String> {
    let mut g = GrepAfter::new(re, pre, after, max);
    for (i, l) in lines(path).enumerate() {
        if g.full() {
            break;
        }
        g.feed(i, &l);
    }
    g.finish()
}

/// `grep -E <re> | head -n max`.
pub fn grep(path: &Path, re: &Regex, max: usize) -> Vec<String> {
    grep_with(path, re, any_line, max)
}

fn grep_with(path: &Path, re: &Regex, pre: Pre, max: usize) -> Vec<String> {
    let mut g = Grep::new(re, pre, max);
    for l in lines(path) {
        if g.full() {
            break;
        }
        g.feed(&l);
    }
    g.finish()
}

/// error_sig LOG — one `header @ file:line:col` line per distinct compiler or clippy error,
/// excluding the "could not compile" and "aborting" summary lines; sorted, unique.
pub fn error_sig(path: &Path) -> Vec<String> {
    let mut sig = ErrorSig::default();
    for l in lines(path) {
        sig.feed(&l);
    }
    sig.finish()
}

/// The hits of `grep -A<after> | head -n <max>`, else the last `n` lines, in one pass.
fn hits_else_tail(path: &Path, re: &Regex, pre: Pre, after: usize, max: usize, n: usize) -> String {
    let mut g = GrepAfter::new(re, pre, after, max);
    let mut t = Tail::new(n);
    for (i, l) in lines(path).enumerate() {
        g.feed(i, &l);
        t.feed(l);
    }
    let hits = g.finish();
    if hits.iter().any(|l| !l.is_empty()) {
        join_trim(&hits)
    } else {
        join_trim(&t.finish())
    }
}

/// first_errors LOG — the first compiler or clippy errors (`grep -A10 | head -n 60`), else the
/// log's last 30 lines.
pub fn first_errors(path: &Path) -> String {
    hits_else_tail(path, re_error(), may_be_error, 10, 60, 30)
}

/// The precheck's compile errors: `grep -A12 | head -n 80`, else the last 40 lines.
pub fn compile_errors(path: &Path) -> String {
    hits_else_tail(path, re_error(), may_be_error, 12, 80, 40)
}

/// leaky_tests LOG — the sorted, unique names of tests nextest reports as LEAK or LEAK-FAIL.
pub fn leaky_tests(path: &Path) -> Vec<String> {
    let set: BTreeSet<String> = lines(path)
        .filter(|l| l.contains("LEAK") && re_leak().is_match(l))
        .map(|l| re_leak_strip().replace(&l, "").into_owned())
        .collect();
    set.into_iter().collect()
}

/// name_leaky SUMMARY NAMES — `(N leaky)` becomes `(N leaky: a, b, +K more)`, at most 5 names;
/// without `(N leaky)` the names are appended; no names, `summary` unchanged.
pub fn name_leaky(summary: &str, names: &[String]) -> String {
    if names.is_empty() {
        return summary.to_string();
    }
    let mut list = names.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
    if names.len() > 5 {
        list.push_str(&format!(", +{} more", names.len() - 5));
    }
    static LEAKY: OnceLock<Regex> = OnceLock::new();
    let re = LEAKY.get_or_init(|| Regex::new(r"\(([0-9]+) leaky\)").expect("a valid regex"));
    if let Some(m) = re.captures(summary) {
        let whole = m.get(0).expect("group 0");
        format!(
            "{}({} leaky: {}){}",
            &summary[..whole.start()],
            &m[1],
            list,
            &summary[whole.end()..]
        )
    } else {
        let s = if summary.is_empty() {
            "nextest"
        } else {
            summary
        };
        format!("{s} (leaky: {list})")
    }
}

/// The last `Summary [...]` line of a nextest log without its prefix, "" when there is none.
pub fn nextest_summary(path: &Path) -> String {
    let mut last = String::new();
    for l in lines(path) {
        if l.contains("Summary [") && re_summary().is_match(&l) {
            last = re_summary_strip().replace(&l, "").into_owned();
        }
    }
    last
}

/// nextest_failing LOG — every test nextest counts as failed, one per entry, sorted, unique,
/// not capped (#4131), each that didn't just fail with its reason: ` (timed out)`,
/// ` (SIGKILL)`, ` (signal 40)`, ` (aborted)`, ` (could not execute)`.
pub fn nextest_failing(path: &Path) -> Vec<String> {
    let mut n = NextestFailing::default();
    for l in lines(path) {
        n.feed(&l);
    }
    n.finish()
}

/// The failing tests to show: those with a reason (timed out, a signal) first, so a hung test
/// is never among the ones cut off (#4131), then the rest, at most 20.
pub fn failing_for_detail(all: &[String]) -> Vec<String> {
    static REASON: OnceLock<Regex> = OnceLock::new();
    let re = REASON.get_or_init(|| Regex::new(r" \([^()]+\)$").expect("a valid regex"));
    all.iter()
        .filter(|t| re.is_match(t))
        .chain(all.iter().filter(|t| !re.is_match(t)))
        .filter(|t| !t.is_empty())
        .take(20)
        .cloned()
        .collect()
}

/// The panic and assertion lines, at most `max`.
pub fn panics(path: &Path, max: usize) -> Vec<String> {
    let mut g = panic_grep(max);
    for l in lines(path) {
        if g.full() {
            break;
        }
        g.feed(&l);
    }
    g.finish()
}

/// The collector of the panic and assertion lines, at most `max`.
fn panic_grep(max: usize) -> Grep<'static> {
    Grep::new(re_panic(), may_be_panic, max)
}

/// The readers of exit-code, which every reader kind can fall back to: the failing tests of
/// the test runners, nextest's, the error lines and the last lines. One wiring, fed a line at
/// a time by [`cmd_errors`], [`tw_failing_tests`] and [`read_failure_from`].
struct ExitCodeReaders {
    runner: RunnerTests,
    nextest: NextestFailing,
    errs: Grep<'static>,
    last: Tail,
}

/// What [`ExitCodeReaders`] read.
struct ExitCodeRead {
    /// Every test nextest counts as failed.
    nextest: Vec<String>,
    /// The failing tests of the test runners, at most 20.
    tests: Vec<String>,
    /// The error lines, else the last lines.
    errors: String,
}

impl ExitCodeReaders {
    fn new() -> Self {
        Self {
            runner: RunnerTests::default(),
            nextest: NextestFailing::default(),
            errs: Grep::new(re_cmd_error(), may_be_cmd_error, 40),
            last: Tail::new(30),
        }
    }

    fn feed(&mut self, l: String) {
        if l.len() >= MIN_MATCH_BYTES {
            self.runner.feed(&l);
            self.nextest.feed(&l);
            self.errs.feed(&l);
        }
        self.last.feed(l);
    }

    fn finish(self) -> ExitCodeRead {
        let nextest = self.nextest.finish();
        ExitCodeRead {
            tests: self.runner.finish(&nextest),
            errors: cmd_errors_text(self.errs.finish(), self.last.finish()),
            nextest,
        }
    }
}

/// cmd_errors LOG — the first error-like lines of a configured command's log (40), else its
/// last 30 lines.
pub fn cmd_errors(path: &Path) -> String {
    let mut r = ExitCodeReaders::new();
    for l in lines(path) {
        r.feed(l);
    }
    r.finish().errors
}

fn cmd_errors_text(hits: Vec<String>, tail: Vec<String>) -> String {
    if hits.is_empty() {
        join_trim(&tail)
    } else {
        join_trim(&hits)
    }
}

/// tw_failing_tests LOG — the failing test names a test runner printed, sorted, unique, at
/// most 20: XCTest, Swift Testing, libtest, nextest, pytest, jest/vitest.
pub fn tw_failing_tests(path: &Path) -> Vec<String> {
    let mut r = ExitCodeReaders::new();
    for l in lines(path) {
        r.feed(l);
    }
    r.finish().tests
}

/// The validate log's `FAIL` and `✗` lines, at most `max`.
pub fn validate_failures(path: &Path, max: usize) -> Vec<String> {
    grep_with(path, re_validate_fail(), may_be_validate_fail, max)
}

/// The script tests' `passed: N, failed: M` line, the last one, "" when there is none.
pub fn script_summary(path: &Path) -> String {
    lines(path)
        .filter(|l| l.starts_with("passed: ") && re_script_summary().is_match(l))
        .last()
        .unwrap_or_default()
}

/// The script tests' failing cases: `grep -A3 '^FAIL  ' | head -n 60`, else the last 30 lines.
pub fn script_failures(path: &Path) -> String {
    hits_else_tail(path, re_script_fail(), may_be_script_fail, 3, 60, 30)
}

/// The script tests' failing case names, sorted, unique.
pub fn script_failure_names(path: &Path) -> Vec<String> {
    let set: BTreeSet<String> = lines(path)
        .filter(|l| may_be_script_fail(l) && re_script_fail().is_match(l))
        .map(|l| re_script_fail_strip().replace(&l, "").into_owned())
        .collect();
    set.into_iter().collect()
}

/// What a reader made of a failing command's output.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reading {
    /// The failing test names it found (at most 20).
    pub tests: Vec<String>,
    /// The error lines to show.
    pub errors: String,
    /// The failure signature entries; empty: the check name alone.
    pub items: Vec<String>,
    /// Set when the configured reader couldn't read the output and exit-code read it.
    pub note: Option<String>,
}

/// Read a failing configured command's log with `kind`. A `nextest` log without a failing test
/// is read as `cargo`; a `cargo` log without an `error:` line falls back to `exit-code`, with a
/// note naming the configured reader.
pub fn read_failure(kind: ReaderKind, path: &Path) -> Reading {
    read_failure_from(kind, || File::open(path).ok().map(BufReader::new))
}

/// [`read_failure`] on the log `open` gives, which it calls once (#4695): one pass feeds every
/// reader `kind` can reach, its fallbacks included, and then the reading is picked from them.
fn read_failure_from<R: BufRead>(kind: ReaderKind, mut open: impl FnMut() -> Option<R>) -> Reading {
    let mut base = ExitCodeReaders::new();
    // nextest's panics, and cargo's errors and signature.
    let mut panic_lines = (kind == ReaderKind::Nextest).then(|| panic_grep(20));
    let mut cargo = (kind != ReaderKind::ExitCode).then(|| {
        (
            GrepAfter::new(re_error(), may_be_error, 10, 60),
            ErrorSig::default(),
        )
    });
    for (i, l) in lines_from(open()).enumerate() {
        if l.len() >= MIN_MATCH_BYTES {
            if let Some(p) = panic_lines.as_mut() {
                p.feed(&l);
            }
            if let Some((_, sig)) = cargo.as_mut() {
                sig.feed(&l);
            }
        }
        // Still fed a short line: it can be another's `-A` context.
        if let Some((hits, _)) = cargo.as_mut() {
            hits.feed(i, &l);
        }
        base.feed(l);
    }
    let ExitCodeRead {
        nextest: all,
        tests,
        errors,
    } = base.finish();
    if let Some(p) = panic_lines {
        if !all.is_empty() {
            return Reading {
                tests: failing_for_detail(&all),
                errors: join_trim(&p.finish()),
                items: all,
                note: None,
            };
        }
    }
    if let Some((hits, sig)) = cargo {
        let hits = hits.finish();
        if hits.iter().any(|l| re_error().is_match(l)) {
            return Reading {
                tests: Vec::new(),
                errors: join_trim(&hits),
                items: sig.finish(),
                note: None,
            };
        }
    }
    Reading {
        tests,
        errors,
        items: Vec::new(),
        note: (kind != ReaderKind::ExitCode).then(|| {
            format!(
                "reader {} could not read the output; read by exit code",
                kind.as_str()
            )
        }),
    }
}

#[cfg(test)]
mod tests;
