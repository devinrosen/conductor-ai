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
re!(re_error_summary, r"^error: (could not compile|aborting due to)");
// error_sig: `hdr != "" && /^[[:space:]]*-->/ { sub(/^[[:space:]]*--> */, "") ... }`
re!(re_arrow, r"^\s*-->");
re!(re_arrow_strip, r"^\s*--> *");
// leaky_tests: `grep -E '^\s*LEAK(-FAIL)? \['`
re!(re_leak, r"^\s*LEAK(-FAIL)? \[");
// leaky_tests: `sed -E 's/^[[:space:]]*[A-Z-]+ \[[^]]*\][[:space:]]*(\([0-9]+\/[0-9]+\)[[:space:]]*)?//'`
re!(re_leak_strip, r"^\s*[A-Z-]+ \[[^\]]*\]\s*(\([0-9]+/[0-9]+\)\s*)?");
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
fn clean_line(raw: &[u8]) -> String {
    let raw = raw.strip_suffix(b"\n").unwrap_or(raw);
    let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
    let s = strip_ansi(&String::from_utf8_lossy(raw));
    if s.chars().count() > MAX_LINE_CHARS {
        s.chars().take(MAX_LINE_CHARS).collect()
    } else {
        s
    }
}

/// The lines of the log at `path`, streamed; none when it can't be read.
pub fn lines(path: &Path) -> impl Iterator<Item = String> {
    let mut reader = File::open(path).ok().map(BufReader::new);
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

/// `tail -n n`.
pub fn tail(path: &Path, n: usize) -> Vec<String> {
    let mut q: VecDeque<String> = VecDeque::with_capacity(n + 1);
    for l in lines(path) {
        if n == 0 {
            break;
        }
        if q.len() == n {
            q.pop_front();
        }
        q.push_back(l);
    }
    q.into_iter().collect()
}

/// `grep -E -A<after> <re> | head -n <max>`: each matching line and up to `after` lines after
/// it, with a `--` line between groups that don't touch.
pub fn grep_after(path: &Path, re: &Regex, after: usize, max: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut last_printed: Option<usize> = None;
    let mut left = 0usize;
    for (i, l) in lines(path).enumerate() {
        if out.len() >= max {
            break;
        }
        let hit = re.is_match(&l);
        if hit || left > 0 {
            if let Some(p) = last_printed {
                if p + 1 != i {
                    out.push("--".to_string());
                    if out.len() >= max {
                        break;
                    }
                }
            }
            out.push(l);
            last_printed = Some(i);
            left = if hit { after } else { left - 1 };
        }
    }
    out.truncate(max);
    out
}

/// `grep -E <re> | head -n max`.
pub fn grep(path: &Path, re: &Regex, max: usize) -> Vec<String> {
    lines(path).filter(|l| re.is_match(l)).take(max).collect()
}

/// error_sig LOG — one `header @ file:line:col` line per distinct compiler or clippy error,
/// excluding the "could not compile" and "aborting" summary lines; sorted, unique.
pub fn error_sig(path: &Path) -> Vec<String> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    let mut hdr = String::new();
    for l in lines(path) {
        if re_error().is_match(&l) {
            if !hdr.is_empty() {
                out.insert(std::mem::take(&mut hdr));
            }
            if re_error_summary().is_match(&l) {
                hdr.clear();
                continue;
            }
            hdr = l;
            continue;
        }
        if !hdr.is_empty() && re_arrow().is_match(&l) {
            let loc = re_arrow_strip().replace(&l, "");
            out.insert(format!("{hdr} @ {loc}"));
            hdr.clear();
        }
    }
    if !hdr.is_empty() {
        out.insert(hdr);
    }
    out.into_iter().collect()
}

/// first_errors LOG — the first compiler or clippy errors (`grep -A10 | head -n 60`), else the
/// log's last 30 lines.
pub fn first_errors(path: &Path) -> String {
    let hits = grep_after(path, re_error(), 10, 60);
    if hits.iter().any(|l| !l.is_empty()) {
        join_trim(&hits)
    } else {
        join_trim(&tail(path, 30))
    }
}

/// The precheck's compile errors: `grep -A12 | head -n 80`, else the last 40 lines.
pub fn compile_errors(path: &Path) -> String {
    let hits = grep_after(path, re_error(), 12, 80);
    if hits.iter().any(|l| !l.is_empty()) {
        join_trim(&hits)
    } else {
        join_trim(&tail(path, 40))
    }
}

/// leaky_tests LOG — the sorted, unique names of tests nextest reports as LEAK or LEAK-FAIL.
pub fn leaky_tests(path: &Path) -> Vec<String> {
    let set: BTreeSet<String> = lines(path)
        .filter(|l| re_leak().is_match(l))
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
    let mut list = names
        .iter()
        .take(5)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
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
        if re_summary().is_match(&l) {
            last = re_summary_strip().replace(&l, "").into_owned();
        }
    }
    last
}

/// nextest_failing LOG — every test nextest counts as failed, one per entry, sorted, unique,
/// not capped (#4131), each that didn't just fail with its reason: ` (timed out)`,
/// ` (SIGKILL)`, ` (signal 40)`, ` (aborted)`, ` (could not execute)`.
pub fn nextest_failing(path: &Path) -> Vec<String> {
    let mut set: BTreeSet<String> = BTreeSet::new();
    for l in lines(path) {
        let Some(c) = re_nextest_status().captures(&l) else {
            continue;
        };
        let status = c.get(1).map_or("", |m| m.as_str()).to_string();
        let rest = l[c.get(0).expect("group 0").end()..]
            .trim_end_matches(|ch: char| ch.is_ascii_whitespace())
            .to_string();
        let entry = match status.as_str() {
            "FAIL" | "FAIL + LEAK" | "LEAK-FAIL" => rest,
            "TIMEOUT" => format!("{rest} (timed out)"),
            "XFAIL" => format!("{rest} (could not execute)"),
            "ABORT" => format!("{rest} (aborted)"),
            s if s.starts_with("ABORT SIG ") => {
                format!("{rest} (signal {})", &s["ABORT SIG ".len()..])
            }
            s => format!("{rest} ({s})"),
        };
        set.insert(entry);
    }
    set.into_iter().collect()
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
    grep(path, re_panic(), max)
}

/// cmd_errors LOG — the first error-like lines of a configured command's log (40), else its
/// last 30 lines.
pub fn cmd_errors(path: &Path) -> String {
    let hits = grep(path, re_cmd_error(), 40);
    if hits.is_empty() {
        join_trim(&tail(path, 30))
    } else {
        join_trim(&hits)
    }
}

/// tw_failing_tests LOG — the failing test names a test runner printed, sorted, unique, at
/// most 20: XCTest, Swift Testing, libtest, nextest, pytest, jest/vitest.
pub fn tw_failing_tests(path: &Path) -> Vec<String> {
    let mut set: BTreeSet<String> = BTreeSet::new();
    let mut add = |s: &str| {
        let t = s.trim_end_matches(|c: char| c.is_ascii_whitespace());
        if !t.is_empty() {
            set.insert(t.to_string());
        }
    };
    for l in lines(path) {
        for re in [re_xctest(), re_swift(), re_libtest(), re_pytest()] {
            if let Some(c) = re.captures(&l) {
                add(&c[1]);
            }
        }
        if let Some(c) = re_jest().captures(&l) {
            add(&re_jest_time().replace(&c[2], ""));
        }
        if let Some(c) = re_jest_suite().captures(&l) {
            add(&c[1]);
        }
    }
    for t in nextest_failing(path) {
        add(&t);
    }
    set.into_iter().take(20).collect()
}

/// The validate log's `FAIL` and `✗` lines, at most `max`.
pub fn validate_failures(path: &Path, max: usize) -> Vec<String> {
    grep(path, re_validate_fail(), max)
}

/// The script tests' `passed: N, failed: M` line, the last one, "" when there is none.
pub fn script_summary(path: &Path) -> String {
    lines(path)
        .filter(|l| re_script_summary().is_match(l))
        .last()
        .unwrap_or_default()
}

/// The script tests' failing cases: `grep -A3 '^FAIL  ' | head -n 60`, else the last 30 lines.
pub fn script_failures(path: &Path) -> String {
    let hits = grep_after(path, re_script_fail(), 3, 60);
    if hits.iter().any(|l| !l.is_empty()) {
        join_trim(&hits)
    } else {
        join_trim(&tail(path, 30))
    }
}

/// The script tests' failing case names, sorted, unique.
pub fn script_failure_names(path: &Path) -> Vec<String> {
    let set: BTreeSet<String> = lines(path)
        .filter(|l| re_script_fail().is_match(l))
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
    match kind {
        ReaderKind::ExitCode => Reading {
            tests: tw_failing_tests(path),
            errors: cmd_errors(path),
            items: Vec::new(),
            note: None,
        },
        ReaderKind::Nextest => {
            let all = nextest_failing(path);
            if !all.is_empty() {
                return Reading {
                    tests: failing_for_detail(&all),
                    errors: join_trim(&panics(path, 20)),
                    items: all,
                    note: None,
                };
            }
            read_cargo(path).unwrap_or_else(|| fallback(kind, path))
        }
        ReaderKind::Cargo => read_cargo(path).unwrap_or_else(|| fallback(kind, path)),
    }
}

fn read_cargo(path: &Path) -> Option<Reading> {
    let hits = grep_after(path, re_error(), 10, 60);
    if !hits.iter().any(|l| re_error().is_match(l)) {
        return None;
    }
    Some(Reading {
        tests: Vec::new(),
        errors: join_trim(&hits),
        items: error_sig(path),
        note: None,
    })
}

fn fallback(kind: ReaderKind, path: &Path) -> Reading {
    Reading {
        note: Some(format!(
            "reader {} could not read the output; read by exit code",
            kind.as_str()
        )),
        ..read_failure(ReaderKind::ExitCode, path)
    }
}

#[cfg(test)]
mod tests;
