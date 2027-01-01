//! The progress lines on their own (#4329): what a command's output says about its progress, and
//! when a line is printed, on made-up instants.

use super::*;
use runkon_events::EventWriter;

/// A reporter with the real intervals, its sink and the time it starts at.
fn reporter() -> (Reporter, SharedSink, Instant) {
    let sink = SharedSink::default();
    (Reporter::new(Box::new(sink.clone())), sink, Instant::now())
}

fn at(t0: Instant, millis: u64) -> Instant {
    t0 + Duration::from_millis(millis)
}

fn count_line(name: &str, done: u64, total: u64) -> String {
    format!("<<<PROGRESS>>> {{\"doing\":\"{name}\",\"done\":{done},\"total\":{total}}}\n")
}

/// nextest's line for the finished test `done` of `total`.
fn pass(done: u64, total: u64) -> String {
    format!("        PASS [   0.010s] ({done:>4}/{total}) krate tests::t{done}\n")
}

/// The feed after `text`, given in one chunk.
fn fed(text: &str) -> Arc<Mutex<Feed>> {
    let feed: Arc<Mutex<Feed>> = Arc::default();
    Scanner::new(feed.clone()).push(text.as_bytes());
    feed
}

/// Lines of a real nextest run in CI, with its colours, and the counter after each. The two leaky
/// ones are passing lines of that run with nextest's other status.
#[test]
fn the_counter_follows_recorded_nextest_output() {
    let recorded = [
        (
            "\x1b[32;1m        PASS\x1b[0m [   0.208s] (1181/3378) \x1b[35;1mconductor-core\x1b[0m \x1b[36mqueue::base_check::tests\x1b[0m\x1b[36m::\x1b[0m\x1b[34;1ma_command_that_outlives_its_timeout_is_killed\x1b[0m",
            1181,
        ),
        (
            "\x1b[32;1m        PASS\x1b[0m [   0.252s] (1183/3378) \x1b[35;1mconductor-core\x1b[0m \x1b[36mqueue::base_check::tests\x1b[0m\x1b[36m::\x1b[0m\x1b[34;1ma_clean_merge_without_verify_toml_is_pushed_with_no_build\x1b[0m",
            1183,
        ),
        (
            "\x1b[31;1m        FAIL\x1b[0m [   0.511s] (1184/3378) \x1b[35;1mconductor-core\x1b[0m \x1b[36mprocess_group::tests\x1b[0m\x1b[36m::\x1b[0m\x1b[34;1ma_group_that_ignores_the_signal_is_killed_after_the_grace\x1b[0m",
            1184,
        ),
        (
            "    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 4626 filtered out; finished in 0.50s",
            1184,
        ),
        (
            "\x1b[33;1m        LEAK\x1b[0m [   0.163s] (1185/3378) \x1b[35;1mconductor-core\x1b[0m \x1b[36mqueue::base_check::tests\x1b[0m\x1b[36m::\x1b[0m\x1b[34;1ma_dirty_worktree_is_skipped\x1b[0m",
            1185,
        ),
        (
            "\x1b[31;1m FAIL + LEAK\x1b[0m [   0.249s] (1186/3378) \x1b[35;1mconductor-core\x1b[0m \x1b[36mqueue::base_check::tests\x1b[0m\x1b[36m::\x1b[0m\x1b[34;1ma_conflict_is_reported_with_the_files_and_leaves_the_branch\x1b[0m",
            1186,
        ),
        (
            "\x1b[32;1m        PASS\x1b[0m [   2.061s] (1187/3378) \x1b[35;1mconductor-core\x1b[0m \x1b[36mpipeline::verify_run::tests\x1b[0m\x1b[36m::\x1b[0m\x1b[34;1ma_background_process_holding_the_output_doesnt_hang_the_run\x1b[0m",
            1187,
        ),
        (
            "\x1b[31;1m     Summary\x1b[0m [  73.526s] \x1b[1m1187\x1b[0m/\x1b[1m3378\x1b[0m tests run: \x1b[1m1186\x1b[0m \x1b[32;1mpassed\x1b[0m, \x1b[1m1\x1b[0m \x1b[31;1mfailed\x1b[0m, \x1b[1m3328\x1b[0m \x1b[33;1mskipped\x1b[0m",
            1187,
        ),
        (
            "\x1b[31;1m        FAIL\x1b[0m [   0.511s] (1184/3378) \x1b[35;1mconductor-core\x1b[0m \x1b[36mprocess_group::tests\x1b[0m\x1b[36m::\x1b[0m\x1b[34;1ma_group_that_ignores_the_signal_is_killed_after_the_grace\x1b[0m",
            1187,
        ),
    ];
    let feed: Arc<Mutex<Feed>> = Arc::default();
    let mut scanner = Scanner::new(feed.clone());
    for (line, done) in recorded {
        scanner.push(format!("{line}\n").as_bytes());
        // The last line is the failure nextest prints again, with its old counter.
        assert_eq!(lock(&feed).count, Some((done, 3378)), "{line}");
    }
    // The next run of the same command counts again.
    scanner.push(b"    Starting 2 tests across 1 binary (5 tests skipped)\n");
    scanner.push(pass(1, 2).as_bytes());
    assert_eq!(lock(&feed).count, Some((1, 2)));
}

#[test]
fn every_nextest_status_has_a_counter_and_other_lines_have_none() {
    for status in [
        "PASS",
        "FAIL",
        "LEAK",
        "LEAK-FAIL",
        "FAIL + LEAK",
        "TIMEOUT-PASS",
        "SIGABRT",
        "TRY 1 FAIL",
        "FLAKY 2/3",
    ] {
        let feed = fed(&format!("  {status} [   0.1s] ( 43/740) krate a::b\n"));
        assert_eq!(lock(&feed).count, Some((43, 740)), "{status}");
    }
    for line in [
        "        SLOW [> 60.000s] (─────────) krate a::b",
        "test a::b ... ok",
        "PASS (43/740) krate a::b",
        "Compiling krate v0.1.0 (/x/y) [1/2]",
    ] {
        let feed = fed(&format!("{line}\n"));
        assert_eq!(lock(&feed).count, None, "{line}");
        assert!(lock(&feed).printed, "{line}");
    }
}

#[test]
fn only_a_valid_progress_line_is_the_commands_own() {
    for valid in [
        r#"<<<PROGRESS>>> {"doing": "UI tests", "done": 43, "total": 74}"#,
        r#"<<<PROGRESS>>>{"doing":"x"}"#,
        r#"<<<PROGRESS>>> {"doing":"x","done":null,"other":[1]}"#,
        "<<<PROGRESS>>> {\"doing\":\"x\"}\r",
    ] {
        let feed = fed(&format!("{valid}\n"));
        assert_eq!(lock(&feed).own.as_deref(), Some(valid.as_bytes()));
    }
    let long = format!(r#"<<<PROGRESS>>> {{"doing":"{}"}}"#, "x".repeat(1024));
    let very_long = format!(r#"<<<PROGRESS>>> {{"doing":"{}"}}"#, "x".repeat(9000));
    for invalid in [
        r#" <<<PROGRESS>>> {"doing":"x"}"#,
        r#"<<<PROGRESS>>> {"done":1,"total":2}"#,
        r#"<<<PROGRESS>>> {"doing":3}"#,
        r#"<<<PROGRESS>>> {"doing":"x","done":-1}"#,
        r#"<<<PROGRESS>>> {"doing":"x","done":1.5}"#,
        r#"<<<PROGRESS>>> ["doing"]"#,
        "<<<PROGRESS>>> UI tests",
        long.as_str(),
        very_long.as_str(),
    ] {
        let feed = fed(&format!("{invalid}\n"));
        assert_eq!(lock(&feed).own, None, "{invalid}");
        assert!(lock(&feed).printed, "{invalid}");
    }
    // Not finished: ignored, as the engine does.
    assert_eq!(lock(&fed(r#"<<<PROGRESS>>> {"doing":"x"}"#)).own, None);
}

#[test]
fn a_line_split_over_chunks_is_read_whole_and_a_long_one_doesnt_hide_the_next() {
    let feed: Arc<Mutex<Feed>> = Arc::default();
    let mut scanner = Scanner::new(feed.clone());
    scanner.push(b"<<<PROG");
    scanner.push(b"RESS>>> {\"doing\":");
    scanner.push(b"\"x\"}");
    assert_eq!(lock(&feed).own, None);
    scanner.push(b"\n");
    assert_eq!(
        lock(&feed).own.as_deref(),
        Some(&b"<<<PROGRESS>>> {\"doing\":\"x\"}"[..])
    );
    for _ in 0..3 {
        scanner.push(&[b'y'; SCAN_LINE_MAX]);
    }
    assert_eq!(scanner.line.len(), SCAN_LINE_MAX);
    scanner.push(format!("\n{}", pass(3, 9)).as_bytes());
    assert_eq!(lock(&feed).count, Some((3, 9)));
}

#[test]
fn many_changes_in_a_second_give_one_line_after_the_first() {
    let (mut r, sink, t0) = reporter();
    r.start("tests", t0);
    assert_eq!(sink.take(), "<<<PROGRESS>>> {\"doing\":\"tests\"}\n");
    let mut scanner = Scanner::new(r.command());
    for i in 1..=100 {
        scanner.push(pass(i, 200).as_bytes());
        r.tick(at(t0, i * 10));
    }
    r.tick(at(t0, 1999));
    assert_eq!(sink.take(), "");
    r.tick(at(t0, 2000));
    r.tick(at(t0, 2050));
    assert_eq!(sink.take(), count_line("tests", 100, 200));
    // The next one waits for 2 seconds after that.
    scanner.push(pass(101, 200).as_bytes());
    r.tick(at(t0, 3999));
    assert_eq!(sink.take(), "");
    r.tick(at(t0, 4000));
    assert_eq!(sink.take(), count_line("tests", 101, 200));
}

#[test]
fn output_without_a_change_repeats_the_last_line_after_30_seconds() {
    let (mut r, sink, t0) = reporter();
    r.start("build", t0);
    let first = sink.take();
    let mut scanner = Scanner::new(r.command());
    for s in 1..30 {
        scanner.push(b"Compiling x\n");
        r.tick(at(t0, s * 1000));
    }
    assert_eq!(sink.take(), "");
    r.tick(at(t0, 30_000));
    assert_eq!(sink.take(), first);
    // Silent since the repeat: no other one, until it prints again.
    r.tick(at(t0, 90_000));
    assert_eq!(sink.take(), "");
    scanner.push(b"Compiling y\n");
    r.tick(at(t0, 90_050));
    assert_eq!(sink.take(), first);
}

#[test]
fn a_silent_command_gets_no_repeat() {
    let (mut r, sink, t0) = reporter();
    r.start("build", t0);
    sink.take();
    let _feed = r.command();
    for s in 1..600 {
        r.tick(at(t0, s * 1000));
    }
    assert_eq!(sink.take(), "");
}

#[test]
fn a_new_check_prints_at_once_and_a_late_write_to_an_old_feed_changes_nothing() {
    let (mut r, sink, t0) = reporter();
    r.start("one", t0);
    let mut old = Scanner::new(r.command());
    r.start("two", at(t0, 10));
    assert_eq!(
        sink.take(),
        "<<<PROGRESS>>> {\"doing\":\"one\"}\n<<<PROGRESS>>> {\"doing\":\"two\"}\n"
    );
    let _feed = r.command();
    old.push(pass(5, 9).as_bytes());
    old.push(b"<<<PROGRESS>>> {\"doing\":\"late\"}\n");
    r.tick(at(t0, 60_000));
    assert_eq!(sink.take(), "");
}

#[test]
fn a_commands_own_line_takes_the_place_of_verifys_until_it_ends() {
    let (mut r, sink, t0) = reporter();
    r.start("ui", t0);
    sink.take();
    let own = "<<<PROGRESS>>>  {\"total\": 74, \"doing\": \"UI tests\", \"done\": 43}\n";
    let mut scanner = Scanner::new(r.command());
    scanner.push(own.as_bytes());
    scanner.push(pass(1, 2).as_bytes());
    r.tick(at(t0, 2000));
    assert_eq!(sink.take(), own);
    // The check's next command starts over with verify's own lines.
    Scanner::new(r.command()).push(pass(1, 2).as_bytes());
    r.tick(at(t0, 4000));
    assert_eq!(sink.take(), count_line("ui", 1, 2));
}

#[test]
fn a_long_name_with_control_characters_still_gives_a_valid_line() {
    let (mut r, sink, t0) = reporter();
    r.start(&format!("a\n\tb{}", "\"😀".repeat(300)), t0);
    let line = sink.take();
    assert!(is_progress_line(line.trim_end().as_bytes()), "{line}");
    assert!(line.contains("\"ab"), "{line}");
}

#[test]
fn a_silent_reporter_prints_nothing() {
    let mut r = Reporter::silent();
    r.start("x", Instant::now());
    r.tick(Instant::now());
    assert!(r.last.is_none());
}

// --- the copy of the commands' output and the warnings (#4472) -----------------------------

/// A reporter whose copy of the commands' output goes to the second sink.
fn echoing() -> (Reporter, SharedSink, SharedSink) {
    let (lines, copy) = (SharedSink::default(), SharedSink::default());
    let r = Reporter::with_echo(Box::new(lines.clone()), Box::new(copy.clone()));
    (r, lines, copy)
}

#[test]
fn a_command_is_opened_by_its_header_and_its_lines_are_prefixed() {
    let (mut r, lines, copy) = echoing();
    r.start("test: make\ttest", Instant::now());
    let mut feed = r.echo_command("make\ntest");
    feed.push(b"ok\n");
    r.finish();
    assert_eq!(copy.take(), "==> test: maketest: maketest\n| ok\n");
    // The progress lines are where they always were, without the copy.
    assert_eq!(
        lines.take(),
        "<<<PROGRESS>>> {\"doing\":\"test: maketest\"}\n"
    );
}

#[test]
fn the_warnings_come_again_after_the_copied_output() {
    let (mut r, _lines, copy) = echoing();
    r.warn("first");
    r.start("check", Instant::now());
    let mut feed = r.echo_command("cmd");
    feed.push(b"out\n");
    r.warn("second");
    feed.push(b"more\n");
    r.finish();
    r.finish();
    assert_eq!(
        copy.take(),
        format!(
            "WARNING: first\n==> check: cmd\n| out\nWARNING: second\n| more\n{WARNINGS_AGAIN}\nWARNING: first\nWARNING: second\n"
        )
    );
}

#[test]
fn without_copied_output_the_warnings_arent_printed_again() {
    let (mut r, _lines, copy) = echoing();
    r.warn("only");
    r.start("check", Instant::now());
    let _feed = r.echo_command("true");
    drop(r);
    assert_eq!(copy.take(), "WARNING: only\n==> check: true\n");
}

#[test]
fn a_reporter_without_a_copy_copies_nothing() {
    let (mut r, lines, _t0) = reporter();
    r.start("check", Instant::now());
    let mut feed = r.echo_command("cmd");
    feed.push(b"text\n");
    r.finish();
    assert_eq!(lines.take(), "<<<PROGRESS>>> {\"doing\":\"check\"}\n");
}

// --- a command's progress events (#4760) -----------------------------------------------------

fn own(feed: &Arc<Mutex<Feed>>) -> Option<String> {
    lock(feed)
        .own
        .clone()
        .map(|l| String::from_utf8(l).unwrap())
}

#[test]
fn a_progress_event_is_the_same_line_as_a_progress_line() {
    let feed: Arc<Mutex<Feed>> = Arc::default();
    lock(&feed).event("UI tests", Some(43), Some(74), Utc::now());
    assert_eq!(
        own(&feed).unwrap(),
        r#"<<<PROGRESS>>> {"doing":"UI tests","done":43,"total":74}"#
    );
    assert!(lock(&feed).printed);
    lock(&feed).event("build", None, None, Utc::now());
    let line = own(&feed).unwrap();
    assert_eq!(line, r#"<<<PROGRESS>>> {"doing":"build"}"#);
    assert!(is_progress_line(line.as_bytes()));
}

#[test]
fn the_newer_of_a_line_and_an_event_wins() {
    // A line, then an event reported after it: the event.
    let feed = fed("<<<PROGRESS>>> {\"doing\":\"line\"}\n");
    let later = Utc::now() + chrono::TimeDelta::seconds(1);
    lock(&feed).event("event", None, None, later);
    assert_eq!(own(&feed).unwrap(), r#"<<<PROGRESS>>> {"doing":"event"}"#);

    // A line, then an event reported before it but read after: the line stays.
    let feed = fed("<<<PROGRESS>>> {\"doing\":\"line\"}\n");
    let earlier = Utc::now() - chrono::TimeDelta::seconds(60);
    lock(&feed).event("old event", None, None, earlier);
    assert_eq!(own(&feed).unwrap(), "<<<PROGRESS>>> {\"doing\":\"line\"}");

    // An event, then a line printed after it: the line.
    let feed: Arc<Mutex<Feed>> = Arc::default();
    lock(&feed).event("event", None, None, earlier);
    Scanner::new(feed.clone()).push(b"<<<PROGRESS>>> {\"doing\":\"line\"}\n");
    assert_eq!(own(&feed).unwrap(), "<<<PROGRESS>>> {\"doing\":\"line\"}");
}

#[test]
fn a_reporter_prints_a_progress_event_in_place_of_its_own_line() {
    let (mut r, sink, t0) = reporter();
    r.start("check", t0);
    let feed = r.command();
    lock(&feed).event("UI tests", Some(1), Some(3), Utc::now());
    r.tick(at(t0, 2_000));
    r.tick(at(t0, 4_000));
    assert_eq!(
        sink.take(),
        "<<<PROGRESS>>> {\"doing\":\"check\"}\n<<<PROGRESS>>> {\"doing\":\"UI tests\",\"done\":1,\"total\":3}\n"
    );
}

#[test]
fn the_end_of_a_command_reads_its_events_file_to_the_end_and_clears_a_wait_left_in_the_rest() {
    let d = tempfile::tempdir().unwrap();
    let step = d.path().join("step.jsonl");
    let (r, _sink, t0) = reporter();
    let mut r = r.with_relay(runkon_events::Channel::new(&step, runkon_events::JSONL_1));
    r.start("check", t0);
    let events = CommandEvents::create(&d.path().join("1.log"), runkon_events::JSONL_1).unwrap();
    let file = d.path().join("1.log.events");
    // More than one poll (64 KiB) of progress events, then a wait that is never cleared.
    let writer = runkon_events::JsonlWriter::new(&file);
    let progress = StampedEvent::now(ScriptEvent::Progress {
        doing: "x".repeat(200),
        done: Some(1),
        total: Some(2),
    });
    for _ in 0..600 {
        writer.write(&progress).unwrap();
    }
    writer
        .write(&StampedEvent::now(ScriptEvent::WaitPerson {
            message: "look".into(),
        }))
        .unwrap();
    assert!(std::fs::metadata(&file).unwrap().len() > 2 * 64 * 1024);
    r.end_events(Some(events));
    let text = std::fs::read_to_string(&step).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert!(
        lines[0].contains("wait") && lines[0].contains("look"),
        "{text}"
    );
    assert!(lines[1].contains("clear"), "{text}");
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
}

// --- quiet commands (#4619) ------------------------------------------------------------------

#[test]
fn a_valid_own_line_or_nextests_counter_is_progress() {
    let feed = fed("<<<PROGRESS>>> {\"doing\":\"UI tests\",\"done\":1,\"total\":3}\n");
    assert_eq!(
        lock(&feed).quiet(),
        Quiet {
            progressed: true,
            invalid_line: false
        }
    );
    let feed = fed(&pass(1, 3));
    assert_eq!(
        lock(&feed).quiet(),
        Quiet {
            progressed: true,
            invalid_line: false
        }
    );
    // Other output isn't.
    let feed = fed("compiling\nrunning the suite\n");
    assert_eq!(lock(&feed).quiet(), Quiet::default());
}

#[test]
fn only_an_invalid_line_is_no_progress_and_is_recorded() {
    let feed = fed("<<<PROGRESS>>> {\"done\":1}\nother\n");
    assert_eq!(
        lock(&feed).quiet(),
        Quiet {
            progressed: false,
            invalid_line: true
        }
    );
}

/// What a reporter in a script step, judging quiet commands, sees of a command that wrote
/// `events` to its events file.
fn quiet_after_events(events: Vec<ScriptEvent>) -> Option<Quiet> {
    let d = tempfile::tempdir().unwrap();
    let step = d.path().join("step.jsonl");
    let (r, _sink, t0) = reporter();
    let mut r = r
        .with_relay(runkon_events::Channel::new(&step, runkon_events::JSONL_1))
        .with_quiet_after(Duration::ZERO);
    r.start("check", t0);
    let _feed = r.command();
    let log = d.path().join("1.log");
    let mut command_events = r.command_events(&log).unwrap();
    let writer = runkon_events::JsonlWriter::new(&d.path().join("1.log.events"));
    for e in events {
        writer.write(&StampedEvent::now(e)).unwrap();
    }
    r.relay_events(&mut command_events);
    r.end_events(Some(command_events));
    r.last_quiet()
}

#[test]
fn a_progress_event_is_progress_and_a_wait_isnt() {
    let progress = ScriptEvent::Progress {
        doing: "UI tests".into(),
        done: Some(1),
        total: Some(3),
    };
    assert_eq!(
        quiet_after_events(vec![progress]),
        Some(Quiet {
            progressed: true,
            invalid_line: false
        })
    );
    let waits = vec![
        ScriptEvent::WaitPerson {
            message: "Unlock".into(),
        },
        ScriptEvent::WaitClear,
    ];
    assert_eq!(quiet_after_events(waits), Some(Quiet::default()));
    assert_eq!(quiet_after_events(Vec::new()), Some(Quiet::default()));
}

#[test]
fn a_reporter_that_doesnt_judge_or_a_command_without_events_gives_nothing() {
    // Off by default.
    let (mut r, _sink, t0) = reporter();
    r.start("check", t0);
    let _feed = r.command();
    assert_eq!(r.last_quiet(), None);
    r.warn_quiet("slow.sh", Duration::from_secs(600), &Quiet::default());
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    // On, but the command had no events file (no step relay): verify can't tell.
    let (r, _sink, t0) = reporter();
    let mut r = r.with_quiet_after(Duration::ZERO);
    r.start("check", t0);
    let _feed = r.command();
    assert!(r
        .command_events(std::path::Path::new("/nonexistent/1.log"))
        .is_none());
    assert_eq!(r.last_quiet(), None);
}

#[test]
fn a_quiet_command_is_warned_about_once() {
    let (r, _sink, _t0) = reporter();
    let mut r = r.with_quiet_after(Duration::from_secs(60));
    let quiet = Quiet::default();
    r.warn_quiet("slow.sh", Duration::from_secs(59), &quiet);
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    r.warn_quiet("slow.sh", Duration::from_secs(250), &quiet);
    r.warn_quiet("slow.sh", Duration::from_secs(250), &quiet);
    assert_eq!(
        r.warnings,
        ["WARNING: slow.sh ran 4m 10s and never said what it was doing: see \"Progress\" in pipeline/README.md"]
    );
}
