//! The readers against small logs: the shell rules they port and the cases the shell never
//! met (ANSI colour, invalid UTF-8, the reader fallback).

use super::*;
use std::io::Write;

fn log(content: &[u8]) -> tempfile::NamedTempFile {
    let mut f = tempfile::NamedTempFile::new().expect("temp file");
    f.write_all(content).expect("write log");
    f.flush().expect("flush log");
    f
}

fn s(items: &[&str]) -> Vec<String> {
    items.iter().map(|x| x.to_string()).collect()
}

#[test]
fn strip_ansi_drops_colour_and_hyperlinks() {
    assert_eq!(strip_ansi("\u{1b}[31mred\u{1b}[0m"), "red");
    assert_eq!(
        strip_ansi("\u{1b}[1;32m    Finished\u{1b}[0m dev"),
        "    Finished dev"
    );
    assert_eq!(
        strip_ansi("\u{1b}]8;;http://x\u{7}link\u{1b}]8;;\u{1b}\\ end"),
        "link end"
    );
    assert_eq!(strip_ansi("plain"), "plain");
}

#[test]
fn lines_are_lossy_utf8_without_escapes_or_line_ends() {
    let f = log(b"ok \xff\r\n\x1b[31merror\x1b[0m: x\nlast");
    let got: Vec<String> = lines(f.path()).collect();
    assert_eq!(got, s(&["ok \u{FFFD}", "error: x", "last"]));
}

#[test]
fn a_missing_log_has_no_lines() {
    assert_eq!(lines(Path::new("/nonexistent/verify.log")).count(), 0);
}

#[test]
fn a_very_long_line_is_cut() {
    let long = "x".repeat(MAX_LINE_CHARS + 100);
    let f = log(long.as_bytes());
    let got: Vec<String> = lines(f.path()).collect();
    assert_eq!(got[0].chars().count(), MAX_LINE_CHARS);
}

#[test]
fn grep_after_separates_groups_that_dont_touch() {
    let f = log(b"M1\na\nb\nM2\nc\nM3\n");
    let re = Regex::new("^M").unwrap();
    assert_eq!(
        grep_after(f.path(), &re, 1, 60),
        s(&["M1", "a", "--", "M2", "c", "M3"])
    );
    // head -n counts the separator as a line.
    assert_eq!(grep_after(f.path(), &re, 1, 3), s(&["M1", "a", "--"]));
}

#[test]
fn head_and_tail() {
    let f = log(b"1\n2\n3\n4\n");
    assert_eq!(head(f.path(), 2), s(&["1", "2"]));
    assert_eq!(tail(f.path(), 2), s(&["3", "4"]));
    assert!(tail(f.path(), 0).is_empty());
}

#[test]
fn error_sig_pairs_each_error_with_its_location() {
    let f = log(b"error[E0308]: mismatched types\n  --> src/a.rs:3:5\nerror: could not compile `x`\nerror: unused variable\n");
    assert_eq!(
        error_sig(f.path()),
        s(&[
            "error: unused variable",
            "error[E0308]: mismatched types @ src/a.rs:3:5",
        ])
    );
}

#[test]
fn first_errors_falls_back_to_the_tail() {
    let f = log(b"warning: x\nsomething broke\n");
    assert_eq!(first_errors(f.path()), "warning: x\nsomething broke");
    let f = log(b"noise\nerror: bad\n  --> a.rs:1:1\n");
    assert_eq!(first_errors(f.path()), "error: bad\n  --> a.rs:1:1");
}

const NEXTEST: &[u8] = b"        PASS [   0.100s] core tests::e
        FAIL [   0.010s] core tests::a
     TIMEOUT [  60.000s] core tests::b
     SIGSEGV [   0.100s] core tests::c
ABORT SIG 40 [   0.100s] core tests::d
 FAIL + LEAK [   0.100s] (1/3) core tests::f
        LEAK [   0.100s] core tests::g
thread 'tests::a' panicked at src/lib.rs:1:1:
  left: 1
     Summary [  61.000s] 7 tests run: 2 passed (1 leaky), 5 failed
";

#[test]
fn nextest_failing_names_each_failure_with_its_reason() {
    let f = log(NEXTEST);
    assert_eq!(
        nextest_failing(f.path()),
        s(&[
            "core tests::a",
            "core tests::b (timed out)",
            "core tests::c (SIGSEGV)",
            "core tests::d (signal 40)",
            "core tests::f",
        ])
    );
}

#[test]
fn failing_for_detail_puts_the_reasons_first() {
    let all = s(&[
        "core tests::a",
        "core tests::b (timed out)",
        "core tests::f",
    ]);
    assert_eq!(
        failing_for_detail(&all),
        s(&[
            "core tests::b (timed out)",
            "core tests::a",
            "core tests::f"
        ])
    );
    let many: Vec<String> = (0..30).map(|i| format!("t{i:02}")).collect();
    assert_eq!(failing_for_detail(&many).len(), 20);
}

#[test]
fn nextest_summary_leaks_and_panics() {
    let f = log(NEXTEST);
    assert_eq!(
        nextest_summary(f.path()),
        "7 tests run: 2 passed (1 leaky), 5 failed"
    );
    assert_eq!(leaky_tests(f.path()), s(&["core tests::g"]));
    assert_eq!(
        panics(f.path(), 20),
        s(&["thread 'tests::a' panicked at src/lib.rs:1:1:", "  left: 1"])
    );
}

#[test]
fn name_leaky_names_at_most_five() {
    assert_eq!(
        name_leaky("4 passed (2 leaky)", &s(&["x", "y"])),
        "4 passed (2 leaky: x, y)"
    );
    assert_eq!(name_leaky("", &s(&["x"])), "nextest (leaky: x)");
    assert_eq!(name_leaky("4 passed", &[]), "4 passed");
    assert_eq!(
        name_leaky("(6 leaky)", &s(&["a", "b", "c", "d", "e", "f"])),
        "(6 leaky: a, b, c, d, e, +1 more)"
    );
}

#[test]
fn tw_failing_tests_reads_each_runner() {
    let f = log("Test Case '-[MyTests testFoo]' failed (0.1 seconds).
test mod::t ... FAILED
FAILED tests/test_a.py::test_x - assert 1 == 2
  ✕ adds numbers (5 ms)
  ● suite › case
"
    .as_bytes());
    assert_eq!(
        tw_failing_tests(f.path()),
        s(&[
            "MyTests testFoo",
            "adds numbers",
            "mod::t",
            "suite › case",
            "tests/test_a.py::test_x",
        ])
    );
}

#[test]
fn cmd_errors_takes_error_lines_else_the_tail() {
    let f = log(b"building\nError: no such file\nfailed: 2\nfine\n");
    assert_eq!(cmd_errors(f.path()), "Error: no such file\nfailed: 2");
    let f = log(b"one\ntwo\n");
    assert_eq!(cmd_errors(f.path()), "one\ntwo");
}

#[test]
fn script_test_lines() {
    let f = log(b"PASS  a\nFAIL  case one\n  expected x\npassed: 1, failed: 1\n");
    assert_eq!(script_summary(f.path()), "passed: 1, failed: 1");
    assert_eq!(script_failure_names(f.path()), s(&["case one"]));
    assert!(script_failures(f.path()).starts_with("FAIL  case one\n  expected x"));
}

#[test]
fn validate_failures_keep_fail_and_cross_lines() {
    let f = log("ok a\nFAIL b\n  ✗ c\n".as_bytes());
    assert_eq!(validate_failures(f.path(), 10), s(&["FAIL b", "  ✗ c"]));
}

#[test]
fn the_nextest_reader_finds_the_failing_tests() {
    let f = log(NEXTEST);
    let r = read_failure(ReaderKind::Nextest, f.path());
    assert_eq!(r.items.len(), 5);
    assert_eq!(r.tests[0], "core tests::b (timed out)");
    assert!(r.errors.contains("panicked at"));
    assert_eq!(r.note, None);
}

#[test]
fn the_nextest_reader_reads_a_compile_error_as_cargo() {
    let f = log(b"error[E0425]: cannot find value `x`\n --> src/a.rs:2:3\n");
    let r = read_failure(ReaderKind::Nextest, f.path());
    assert_eq!(
        r.items,
        s(&["error[E0425]: cannot find value `x` @ src/a.rs:2:3"])
    );
    assert_eq!(r.note, None);
}

#[test]
fn a_reader_that_cant_read_the_output_falls_back_to_exit_code_with_a_note() {
    let f = log(b"Segmentation fault\nsomething failed: badly\n");
    for kind in [ReaderKind::Cargo, ReaderKind::Nextest] {
        let r = read_failure(kind, f.path());
        assert_eq!(
            r.note.as_deref(),
            Some(
                format!(
                    "reader {} could not read the output; read by exit code",
                    kind.as_str()
                )
                .as_str()
            )
        );
        assert_eq!(r.errors, "something failed: badly");
        assert!(r.items.is_empty());
    }
    let r = read_failure(ReaderKind::ExitCode, f.path());
    assert_eq!(r.note, None);
}

/// One log with failures of every runner: nextest FAIL and TIMEOUT, a panic, libtest, pytest
/// (once in ANSI colour), jest's ✕ and ●, and an `Error:` line, but no `error:` header.
const EVERY_RUNNER: &[u8] = "   Compiling core v0.1.0
        PASS [   0.100s] core tests::e
        FAIL [   0.010s] core tests::a
     TIMEOUT [  60.000s] core tests::b
thread 'tests::a' panicked at src/lib.rs:1:1:
  left: 1
test a::b ... FAILED
FAILED tests/t.py::test_x - assert 1 == 2
\u{1b}[31mFAILED\u{1b}[0m tests/t.py::test_y - boom
  ✕ adds numbers (5 ms)
  ● suite › case
Error: no such file
"
.as_bytes();

#[test]
fn read_failure_opens_the_log_once() {
    let logs: [&[u8]; 4] = [
        EVERY_RUNNER,
        NEXTEST,
        b"error[E0425]: cannot find value `x`\n --> src/a.rs:2:3\n",
        // nextest and cargo can't read this one and fall back to exit-code.
        b"Segmentation fault\nsomething failed: badly\n",
    ];
    for content in logs {
        for kind in [ReaderKind::ExitCode, ReaderKind::Nextest, ReaderKind::Cargo] {
            let opens = std::cell::Cell::new(0usize);
            read_failure_from(kind, || {
                opens.set(opens.get() + 1);
                Some(std::io::Cursor::new(content))
            });
            assert_eq!(opens.get(), 1, "{} opened the log once", kind.as_str());
        }
    }
}

#[test]
fn read_failure_reads_a_log_of_every_runner() {
    let f = log(EVERY_RUNNER);
    let by_exit_code = Reading {
        tests: s(&[
            "a::b",
            "adds numbers",
            "core tests::a",
            "core tests::b (timed out)",
            "suite › case",
            "tests/t.py::test_x",
            "tests/t.py::test_y",
        ]),
        errors: "        FAIL [   0.010s] core tests::a
FAILED tests/t.py::test_x - assert 1 == 2
FAILED tests/t.py::test_y - boom
Error: no such file"
            .to_string(),
        items: Vec::new(),
        note: None,
    };
    assert_eq!(read_failure(ReaderKind::ExitCode, f.path()), by_exit_code);
    assert_eq!(
        read_failure(ReaderKind::Nextest, f.path()),
        Reading {
            tests: s(&["core tests::b (timed out)", "core tests::a"]),
            errors: "thread 'tests::a' panicked at src/lib.rs:1:1:\n  left: 1".to_string(),
            items: s(&["core tests::a", "core tests::b (timed out)"]),
            note: None,
        }
    );
    // No `error:` header: cargo reads it by exit code.
    assert_eq!(
        read_failure(ReaderKind::Cargo, f.path()),
        Reading {
            note: Some("reader cargo could not read the output; read by exit code".to_string()),
            ..by_exit_code
        }
    );
}
