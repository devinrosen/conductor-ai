//! One command's events file on its own (#4760): where it is made, and what a poll reads.

use std::io::Write;

use runkon_events::{JsonlWriter, JSONL_1};

use super::*;

fn append(file: &Path, text: &str) {
    std::fs::OpenOptions::new()
        .append(true)
        .open(file)
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
}

fn write(file: &Path, event: ScriptEvent) {
    JsonlWriter::new(file)
        .write(&StampedEvent::now(event))
        .unwrap();
}

#[test]
fn the_file_is_made_empty_beside_the_log_and_named_in_the_variables() {
    let d = tempfile::tempdir().unwrap();
    let log = d.path().join("3-test.log");
    std::fs::write(log.with_extension("log.events"), "old\n").unwrap();
    let events = CommandEvents::create(&log, JSONL_1).unwrap();
    let file = d.path().join("3-test.log.events");
    assert_eq!(std::fs::read(&file).unwrap(), b"");
    let [(k1, v1), (k2, v2)] = events.vars();
    assert_eq!((k1, v1), ("RUNKON_EVENTS_FILE", file.into_os_string()));
    assert_eq!(
        (k2, v2),
        ("RUNKON_EVENTS_FORMAT", OsString::from("jsonl-1"))
    );
}

#[test]
fn a_file_that_cant_be_made_is_an_error() {
    let d = tempfile::tempdir().unwrap();
    let log = d.path().join("missing/1-test.log");
    let err = CommandEvents::create(&log, JSONL_1).err().unwrap();
    assert!(err.contains("can't be made"), "{err}");
}

#[test]
fn a_poll_reads_what_was_appended_and_keeps_an_unfinished_event() {
    let d = tempfile::tempdir().unwrap();
    let mut events = CommandEvents::create(&d.path().join("1.log"), JSONL_1).unwrap();
    let file = d.path().join("1.log.events");
    assert!(events.poll().events.is_empty());
    write(
        &file,
        ScriptEvent::Progress {
            doing: "UI tests".into(),
            done: Some(1),
            total: Some(3),
        },
    );
    append(&file, r#"{"at":"2026-12-31T18:02:11Z","kind":"wait_per"#);
    let got = events.poll();
    assert_eq!(got.events.len(), 1, "{:?}", got.events);
    assert!(got.problems.is_empty(), "{:?}", got.problems);
    assert!(!events.open_wait());
    append(&file, "son\",\"message\":\"Unlock\"}\n");
    let got = events.poll();
    assert_eq!(
        got.events,
        [StampedEvent::new(
            "2026-12-31T18:02:11Z".parse().unwrap(),
            ScriptEvent::WaitPerson {
                message: "Unlock".into()
            }
        )]
    );
    assert!(events.open_wait());
    // Nothing new: nothing read twice.
    assert!(events.poll().events.is_empty());
    write(&file, ScriptEvent::WaitClear);
    assert_eq!(events.poll().events.len(), 1);
    assert!(!events.open_wait());
}

#[test]
fn a_malformed_event_is_a_problem_and_the_next_one_is_still_read() {
    let d = tempfile::tempdir().unwrap();
    let mut events = CommandEvents::create(&d.path().join("1.log"), JSONL_1).unwrap();
    let file = d.path().join("1.log.events");
    append(&file, "not json\n");
    write(
        &file,
        ScriptEvent::WaitQuiet {
            message: "CI".into(),
            until: None,
        },
    );
    let got = events.poll();
    assert_eq!(got.problems.len(), 1, "{:?}", got.problems);
    assert!(
        got.problems[0].contains("could not be read"),
        "{:?}",
        got.problems
    );
    assert_eq!(got.events.len(), 1);
    assert!(events.open_wait());
}

#[test]
fn a_file_gone_is_a_problem() {
    let d = tempfile::tempdir().unwrap();
    let mut events = CommandEvents::create(&d.path().join("1.log"), JSONL_1).unwrap();
    std::fs::remove_file(d.path().join("1.log.events")).unwrap();
    let got = events.poll();
    assert_eq!(got.problems.len(), 1, "{:?}", got.problems);
    assert!(got.events.is_empty());
}

#[test]
fn a_relay_to_a_relative_file_is_refused() {
    let err = Relay::new(Channel::new("events.jsonl", JSONL_1))
        .err()
        .unwrap();
    assert!(err.contains("absolute"), "{err}");
    let d = tempfile::tempdir().unwrap();
    let relay = Relay::new(Channel::new(d.path().join("step.jsonl"), JSONL_1)).unwrap();
    assert_eq!(relay.format(), JSONL_1);
}

#[test]
fn a_file_that_cant_be_read_is_a_problem_once() {
    let d = tempfile::tempdir().unwrap();
    let mut events = CommandEvents::create(&d.path().join("1.log"), JSONL_1).unwrap();
    std::fs::remove_file(d.path().join("1.log.events")).unwrap();
    assert_eq!(events.poll().problems.len(), 1);
    assert!(events.poll().problems.is_empty());
}
