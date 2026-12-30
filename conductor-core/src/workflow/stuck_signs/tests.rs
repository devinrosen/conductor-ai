//! The stuck signs (#4090), on events in the recorded stream-json format with made-up content.

use std::io::Write as _;
use std::time::{Duration, Instant};

use serde_json::json;

use super::*;
use crate::queue::cost::tests::link_child;
use crate::test_helpers::{create_test_conn, insert_test_wf_run};

/// One line of an assistant message of the agent's own, as Claude's stream-json has it.
fn assistant(message_id: &str) -> String {
    json!({
        "type": "assistant",
        "message": {
            "id": message_id,
            "type": "message",
            "role": "assistant",
            "model": "claude-test",
            "content": [{"type": "text", "text": "Reading the module first."}],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        },
        "parent_tool_use_id": null,
        "session_id": "session-1"
    })
    .to_string()
}

/// A line of a helper's (subagent's) assistant message, inside the agent's tool call `parent`.
fn helper_assistant(message_id: &str, parent: &str) -> String {
    json!({
        "type": "assistant",
        "message": {
            "id": message_id,
            "type": "message",
            "role": "assistant",
            "content": [{"type": "text", "text": "Searching."}]
        },
        "parent_tool_use_id": parent,
        "session_id": "session-1"
    })
    .to_string()
}

/// An assistant message `message_id` that calls `tool` as `tool_use_id`.
fn tool_call(message_id: &str, tool_use_id: &str, tool: &str) -> String {
    json!({
        "type": "assistant",
        "message": {
            "id": message_id,
            "type": "message",
            "role": "assistant",
            "content": [{
                "type": "tool_use",
                "id": tool_use_id,
                "name": tool,
                "input": {"file_path": "/work/src/example.rs", "old_string": "a", "new_string": "b"}
            }]
        },
        "parent_tool_use_id": null,
        "session_id": "session-1"
    })
    .to_string()
}

/// The result of the tool call `tool_use_id`.
fn tool_result(tool_use_id: &str, is_error: bool) -> String {
    json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": tool_use_id,
                "content": "done",
                "is_error": is_error
            }]
        },
        "parent_tool_use_id": null,
        "session_id": "session-1"
    })
    .to_string()
}

/// Run `watch` over `turns` turns of the agent's own, reading the worktree as `tree` gives it at
/// each turn whenever the watch asks, from before the first turn. The sign, when given.
fn drive(watch: &mut NoChangeWatch, turns: u32, tree: impl Fn(u32) -> String) -> Option<SignSeen> {
    let mut seen = None;
    if watch.wants_sample() {
        seen = seen.or(watch.on_sample(Some(&tree(0))));
    }
    for turn in 1..=turns {
        watch.on_line(&assistant(&format!("msg_{turn:03}")));
        if watch.wants_sample() {
            let sign = watch.on_sample(Some(&tree(turn)));
            assert!(
                seen.is_none() || sign.is_none(),
                "a sign is given once at most"
            );
            seen = seen.or(sign);
        }
    }
    seen
}

fn same_tree(_: u32) -> String {
    "tree-a".to_string()
}

#[test]
fn twenty_turns_without_a_change_warn_once_and_name_the_turns() {
    let mut watch = NoChangeWatch::new(20);
    let seen = drive(&mut watch, 40, same_tree).expect("a sign at 20 turns");
    assert_eq!(seen.sign, StuckSign::NoChange);
    assert_eq!(seen.turn, 20);
    assert_eq!(
        seen.detail,
        "no change to the worktree in 20 turns (turns 1\u{2013}20)"
    );
    assert!(!watch.wants_sample(), "nothing more is read once warned");
}

#[test]
fn nineteen_turns_without_a_change_dont_warn() {
    let mut watch = NoChangeWatch::new(20);
    assert_eq!(drive(&mut watch, 19, same_tree), None);
    assert_eq!(watch.turns(), 19);
}

#[test]
fn a_changed_worktree_starts_the_count_again() {
    let changed_at_10 = |turn: u32| if turn < 10 { "tree-a" } else { "tree-b" }.to_string();
    let mut watch = NoChangeWatch::new(20);
    assert_eq!(drive(&mut watch, 29, changed_at_10), None);

    let mut watch = NoChangeWatch::new(20);
    let seen = drive(&mut watch, 30, changed_at_10).expect("20 turns after the change");
    assert_eq!(seen.turn, 30);
    assert_eq!(
        seen.detail,
        "no change to the worktree in 20 turns (turns 11\u{2013}30)"
    );
}

#[test]
fn a_threshold_between_reads_is_read_at_its_turn() {
    let mut watch = NoChangeWatch::new(22);
    let seen = drive(&mut watch, 30, same_tree).expect("a sign at 22 turns");
    assert_eq!(seen.turn, 22);
}

#[test]
fn a_tree_that_cant_be_read_tells_nothing() {
    let mut watch = NoChangeWatch::new(20);
    assert_eq!(watch.on_sample(None), None);
    for turn in 1..=40 {
        watch.on_line(&assistant(&format!("msg_{turn:03}")));
        if watch.wants_sample() {
            assert_eq!(watch.on_sample(None), None);
        }
    }
}

#[test]
fn a_helpers_messages_add_no_turns() {
    let mut watch = NoChangeWatch::new(20);
    watch.on_line(&tool_call("msg_001", "toolu_task", "Task"));
    for n in 0..50 {
        watch.on_line(&helper_assistant(
            &format!("msg_helper_{n:03}"),
            "toolu_task",
        ));
    }
    assert_eq!(watch.turns(), 1);
    // So a long helper call gives no sign by itself.
    let mut watch = NoChangeWatch::new(20);
    assert_eq!(watch.on_sample(Some("tree-a")), None);
    watch.on_line(&tool_call("msg_001", "toolu_task", "Task"));
    for n in 0..50 {
        watch.on_line(&helper_assistant(
            &format!("msg_helper_{n:03}"),
            "toolu_task",
        ));
    }
    assert!(!watch.wants_sample());
}

#[test]
fn the_lines_of_one_message_are_one_turn() {
    let mut watch = NoChangeWatch::new(20);
    for _ in 0..4 {
        watch.on_line(&assistant("msg_001"));
    }
    watch.on_line(&assistant("msg_002"));
    watch.on_line("not json");
    watch.on_line("");
    assert_eq!(watch.turns(), 2);
}

#[test]
fn a_successful_edit_asks_for_a_read_and_a_failed_one_doesnt() {
    let mut watch = NoChangeWatch::new(20);
    assert_eq!(watch.on_sample(Some("tree-a")), None);
    watch.on_line(&tool_call("msg_001", "toolu_edit_1", "Edit"));
    watch.on_line(&tool_result("toolu_edit_1", true));
    assert!(!watch.wants_sample(), "a failed edit changes nothing");
    watch.on_line(&tool_call("msg_002", "toolu_edit_2", "Edit"));
    watch.on_line(&tool_result("toolu_edit_2", false));
    assert!(watch.wants_sample());
    assert_eq!(watch.on_sample(Some("tree-b")), None);
    assert!(!watch.wants_sample());
}

#[test]
fn a_step_not_meant_to_change_files_never_warns() {
    let agents = AgentsConfig::default();
    assert!(NoChangeWatch::for_step(false, &agents).is_none());
    assert!(NoChangeWatch::for_step(true, &agents).is_some());
    let off = AgentsConfig {
        stuck_no_change_turns: 0,
        ..AgentsConfig::default()
    };
    assert!(NoChangeWatch::for_step(true, &off).is_none());
}

fn seen_on(run: &str, step: &str, iteration: i64, step_id: &str) -> StuckSignSeen {
    StuckSignSeen {
        sign: StuckSign::NoChange,
        run_id: run.to_string(),
        step_name: step.to_string(),
        iteration,
        step_id: step_id.to_string(),
        agent_run_id: Some(format!("{step_id}-agent")),
        detail: "no change to the worktree in 20 turns (turns 1\u{2013}20)".to_string(),
        turn: 20,
        seen_at: "2026-01-01T00:10:00+00:00".to_string(),
    }
}

#[test]
fn a_second_sight_of_a_sign_on_the_same_occurrence_records_and_sends_nothing() {
    let conn = create_test_conn();
    let first = seen_on("run1", "implement", 0, "step-a");
    assert!(note_seen(&conn, &first, None).unwrap());
    // The attempt that goes on after a stop at the turn limit is a new row of the same occurrence.
    let again = StuckSignSeen {
        step_id: "step-b".to_string(),
        turn: 25,
        ..first.clone()
    };
    assert!(!note_seen(&conn, &again, None).unwrap());
    assert_eq!(
        signs_of_occurrence(&conn, "run1", "implement", 0).unwrap(),
        [first]
    );
    // Another iteration is another occurrence.
    assert!(note_seen(&conn, &seen_on("run1", "implement", 1, "step-c"), None).unwrap());
    assert_eq!(
        signs_of_occurrence(&conn, "run1", "implement", 1)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn a_report_of_a_sign_is_claimed_once() {
    let conn = create_test_conn();
    insert_test_wf_run(&conn, "run1", "ticket-to-pr", "running", None);
    let seen = seen_on("run1", "implement", 0, "step-a");
    assert!(record(&conn, &seen).unwrap());
    assert_eq!(
        unreported_of_run_tree(&conn, "run1").unwrap(),
        std::slice::from_ref(&seen)
    );
    let now = crate::test_helpers::t0();
    assert!(claim(&conn, &seen, now).unwrap());
    assert!(!claim(&conn, &seen, now).unwrap());
    assert!(unreported_of_run_tree(&conn, "run1").unwrap().is_empty());
    // Still shown.
    assert_eq!(signs_of_run_tree(&conn, "run1").unwrap(), [seen]);
}

#[test]
fn a_child_runs_signs_are_the_parents_too() {
    let conn = create_test_conn();
    insert_test_wf_run(&conn, "parent", "ticket-to-pr", "running", None);
    insert_test_wf_run(&conn, "child", "implement-wf", "running", None);
    insert_test_wf_run(&conn, "other", "ticket-to-pr", "running", None);
    link_child(&conn, "parent", "child");
    let seen = seen_on("child", "implement", 0, "step-a");
    assert!(record(&conn, &seen).unwrap());
    assert_eq!(
        signs_of_run_tree(&conn, "parent").unwrap(),
        std::slice::from_ref(&seen)
    );
    assert!(signs_of_run_tree(&conn, "other").unwrap().is_empty());
}

#[test]
fn a_steps_signs_are_those_of_its_attempt_and_have_one_line() {
    let a = seen_on("run", "implement", 0, "step-a");
    let b = seen_on("run", "implement", 0, "step-b");
    let all = [a.clone(), b];
    let of_a: Vec<_> = signs_for_step(&all, "step-a").collect();
    assert_eq!(of_a, vec![&a]);
    assert_eq!(signs_for_step(&all, "step-c").count(), 0);
    assert_eq!(a.line(), format!("stuck (no_change): {}", a.detail));
}

/// A watch on a log file in a temporary directory, read with no wait between polls.
fn watch_on_log(dir: &std::path::Path, threshold: u32) -> StuckWatch {
    let agents = AgentsConfig {
        stuck_no_change_turns: threshold,
        ..AgentsConfig::default()
    };
    StuckWatch::for_step(
        true,
        &agents,
        StepOccurrence {
            workflow_run_id: "run1".to_string(),
            step_id: "step-a".to_string(),
            step_name: "implement".to_string(),
            iteration: 0,
        },
        "agent-run-1",
        dir.join("agent-run-1.log"),
        dir.to_path_buf(),
    )
    .unwrap()
    .with_min_interval(Duration::ZERO)
}

fn append(path: &std::path::Path, text: &str) {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    file.write_all(text.as_bytes()).unwrap();
}

#[test]
fn the_watch_reads_the_log_as_it_grows_and_warns_once() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("agent-run-1.log");
    let mut watch = watch_on_log(dir.path(), 5);
    let mut tree = || Some("tree-a".to_string());
    let now = Instant::now();
    // No log yet: the first read of the worktree.
    assert_eq!(watch.poll_with(now, &mut tree), None);
    for turn in 1..=4 {
        append(&log, &format!("{}\n", assistant(&format!("msg_{turn:03}"))));
        assert_eq!(watch.poll_with(now, &mut tree), None, "turn {turn}");
    }
    // A line still being written isn't a turn yet.
    let fifth = assistant("msg_005");
    append(&log, &fifth[..10]);
    assert_eq!(watch.poll_with(now, &mut tree), None);
    append(&log, &format!("{}\n", &fifth[10..]));
    let seen = watch.poll_with(now, &mut tree).expect("a sign at 5 turns");
    assert_eq!(seen.run_id, "run1");
    assert_eq!(seen.step_name, "implement");
    assert_eq!(seen.step_id, "step-a");
    assert_eq!(seen.agent_run_id.as_deref(), Some("agent-run-1"));
    assert_eq!(seen.turn, 5);
    for turn in 6..=20 {
        append(&log, &format!("{}\n", assistant(&format!("msg_{turn:03}"))));
        assert_eq!(watch.poll_with(now, &mut tree), None);
    }
}

#[test]
fn the_watch_reads_the_log_at_most_once_a_second() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("agent-run-1.log");
    let mut watch = watch_on_log(dir.path(), 1).with_min_interval(POLL_INTERVAL);
    let mut tree = || Some("tree-a".to_string());
    let start = Instant::now();
    assert_eq!(watch.poll_with(start, &mut tree), None);
    append(&log, &format!("{}\n", assistant("msg_001")));
    assert_eq!(watch.poll_with(start, &mut tree), None, "too soon");
    assert!(watch.poll_with(start + POLL_INTERVAL, &mut tree).is_some());
}

/// The signs of many trees, read at once (#4666), are those of each tree on its own: a run in two
/// trees gives its signs to both, and no roots read nothing.
#[test]
fn the_signs_of_many_trees_are_those_of_each_tree() {
    let conn = create_test_conn();
    for run in ["first", "second", "shared", "bare"] {
        insert_test_wf_run(&conn, run, "ticket-to-pr", "running", None);
    }
    link_child(&conn, "first", "shared");
    let own = seen_on("first", "implement", 0, "step-a");
    let of_shared = seen_on("shared", "review", 0, "step-b");
    let of_second = seen_on("second", "implement", 0, "step-c");
    for seen in [&own, &of_shared, &of_second] {
        assert!(record(&conn, seen).unwrap());
    }

    let trees = signs_of_run_trees(&conn, &["first", "second", "shared", "bare"]).unwrap();
    for root in ["first", "second", "shared"] {
        assert_eq!(
            trees[root],
            signs_of_run_tree(&conn, root).unwrap(),
            "{root}"
        );
    }
    assert_eq!(trees["shared"], std::slice::from_ref(&of_shared));
    assert_eq!(trees["first"].len(), 2);
    assert!(!trees.contains_key("bare"));
    assert!(signs_of_run_tree(&conn, "bare").unwrap().is_empty());

    let sink = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let none = crate::db::with_statement_sink(&sink, || signs_of_run_trees(&conn, &[]).unwrap());
    assert!(none.is_empty());
    assert_eq!(sink.load(std::sync::atomic::Ordering::Relaxed), 0);
}
