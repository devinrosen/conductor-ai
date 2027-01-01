//! The quiet-command warning on its own (#4619), with the time passed in.

use super::*;

const QUIET: Quiet = Quiet {
    progressed: false,
    invalid_line: false,
};

fn secs(s: u64) -> Duration {
    Duration::from_secs(s)
}

#[test]
fn sixty_seconds_without_progress_warns_with_the_name_and_time() {
    assert_eq!(
        quiet_warning("scripts/run-tests.sh", secs(60), &QUIET, QUIET_AFTER).as_deref(),
        Some(
            "scripts/run-tests.sh ran 1m 0s and never said what it was doing: see \"Progress\" in pipeline/README.md"
        )
    );
    // The ticket's own example.
    assert_eq!(
        quiet_warning("scripts/run-tests.sh", secs(250), &QUIET, QUIET_AFTER).as_deref(),
        Some(
            "scripts/run-tests.sh ran 4m 10s and never said what it was doing: see \"Progress\" in pipeline/README.md"
        )
    );
}

#[test]
fn fifty_nine_seconds_without_progress_gives_none() {
    assert_eq!(
        quiet_warning("scripts/run-tests.sh", secs(59), &QUIET, QUIET_AFTER),
        None
    );
    assert_eq!(
        quiet_warning(
            "scripts/run-tests.sh",
            Duration::from_millis(59_999),
            &QUIET,
            QUIET_AFTER
        ),
        None
    );
}

#[test]
fn a_command_that_progressed_gives_none() {
    let progressed = Quiet {
        progressed: true,
        invalid_line: true,
    };
    assert_eq!(
        quiet_warning("scripts/run-tests.sh", secs(600), &progressed, QUIET_AFTER),
        None
    );
}

#[test]
fn only_an_invalid_line_gives_the_warning_that_says_so() {
    let invalid = Quiet {
        progressed: false,
        invalid_line: true,
    };
    assert_eq!(
        quiet_warning("scripts/run-tests.sh", secs(250), &invalid, QUIET_AFTER).as_deref(),
        Some(
            "scripts/run-tests.sh ran 4m 10s and never said what it was doing (it printed a progress line that isn't valid): see \"Progress\" in pipeline/README.md"
        )
    );
}

#[test]
fn a_long_command_is_cut_and_its_control_characters_go() {
    let long = format!("echo a\n{}", "x".repeat(80));
    let w = quiet_warning(&long, secs(60), &QUIET, QUIET_AFTER).unwrap();
    let name = w.split(" ran 1m 0s").next().unwrap();
    assert_eq!(name.chars().count(), 60, "{w}");
    assert!(name.starts_with("echo a xxx") && name.ends_with('…'), "{w}");
}

#[test]
fn the_time_reads_in_whole_units() {
    assert_eq!(ran_text(secs(59)), "59s");
    assert_eq!(ran_text(secs(60)), "1m 0s");
    assert_eq!(ran_text(secs(250)), "4m 10s");
    assert_eq!(ran_text(secs(3723)), "1h 2m 3s");
    assert_eq!(ran_text(Duration::from_millis(61_900)), "1m 1s");
}

#[test]
fn the_runs_of_a_suite_give_the_longest_time_and_any_progress() {
    assert_eq!(combined(&[]), None);
    let invalid = Quiet {
        progressed: false,
        invalid_line: true,
    };
    assert_eq!(
        combined(&[(secs(70), QUIET), (secs(90), invalid), (secs(80), QUIET)]),
        Some((secs(90), invalid))
    );
    let progressed = Quiet {
        progressed: true,
        invalid_line: false,
    };
    let (_, q) = combined(&[(secs(70), QUIET), (secs(5), progressed)]).unwrap();
    assert!(q.progressed);
}

#[test]
fn only_a_script_step_with_its_events_file_is_judged() {
    let cmd = OsStr::new("/usr/local/bin/runkon-event");
    assert_eq!(quiet_after_in(None, true), None);
    assert_eq!(quiet_after_in(Some(OsStr::new("")), true), None);
    assert_eq!(quiet_after_in(Some(cmd), false), None);
    assert_eq!(quiet_after_in(Some(cmd), true), Some(QUIET_AFTER));
}
