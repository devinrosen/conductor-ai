//! An agent step stopped at its turn limit (#4089), run through the engine with a stub agent: the
//! first stop goes on by itself, a second one in a row fails the step whatever retries are left,
//! each stop is recorded with the worktree's state, and a limit given to one step of the run
//! holds for that step only.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use runkon_flow::types::StepFailureCause;

use super::pending_runs::{conn, env, params, write, Env};
use super::*;
use crate::workflow::execute_workflow_standalone;
use crate::workflow::turn_limit::{self, NOTHING_CHANGED};
use crate::workflow::types::{RunIdSlot, WorkflowExecStandalone};

const INIT: &str = r#"{"type":"system","subtype":"init","session_id":"s1","model":"stub"}"#;
const RESULT: &str = r#"{"type":"result","result":"<<<FLOW_OUTPUT>>>\n{\"markers\":[],\"context\":\"done\"}\n<<<END_FLOW_OUTPUT>>>","session_id":"s1"}"#;

/// One assistant message, a turn of its own.
fn message(id: &str) -> String {
    format!(
        r#"{{"type":"assistant","message":{{"id":"{id}","content":[{{"type":"text","text":"working"}}],"usage":{{"input_tokens":1,"output_tokens":1,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}}}}"#
    )
}

/// What the stub agent does.
struct Stub {
    /// Its first `stops` runs write two messages and end: a stop at a limit of 1.
    stops: u32,
    /// The messages a run after them writes before its result.
    messages: u32,
    /// Each run appends a line to this file first, a change in the worktree.
    touch: Option<PathBuf>,
}

/// A stub agent as `Stub` says, in `dir`. Its runs are counted in `dir/count`.
fn stub_agent(dir: &Path, stub: &Stub) -> PathBuf {
    let path = dir.join("agent.sh");
    let count = dir.join("count");
    let touch = stub
        .touch
        .as_ref()
        .map(|f| format!("echo \"$n\" >> '{}'\n", f.display()))
        .unwrap_or_default();
    let stopped = format!("'{INIT}' '{}' '{}'", message("m1"), message("m2"));
    let ran: Vec<String> = (1..=stub.messages)
        .map(|i| format!("'{}'", message(&format!("r{i}"))))
        .collect();
    let script = format!(
        "#!/bin/sh\nn=$(cat '{count}' 2>/dev/null || echo 0)\nn=$((n+1))\necho \"$n\" > '{count}'\n\
         {touch}if [ \"$n\" -le {stops} ]; then\n  printf '%s\\n' {stopped}\n  exit 0\nfi\n\
         printf '%s\\n' '{INIT}' {ran} '{RESULT}'\n",
        count = count.display(),
        stops = stub.stops,
        ran = ran.join(" "),
    );
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn git(dir: &Path, args: &[&str]) {
    let st = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .status()
        .unwrap();
    assert!(st.success(), "git {args:?}");
}

/// The test's worktree as a git repository with its files committed.
fn commit_worktree(e: &Env) {
    let p = e.ws.path();
    git(p, &["init", "-q"]);
    git(p, &["add", "-A"]);
    git(p, &["commit", "-q", "--allow-empty", "-m", "init"]);
}

fn run_with(e: &Env, body: &str, agent: PathBuf) -> (bool, String) {
    run_with_slot(e, body, agent, None)
}

fn run_with_slot(
    e: &Env,
    body: &str,
    agent: PathBuf,
    run_id_notify: Option<RunIdSlot>,
) -> (bool, String) {
    let ran = execute_workflow_standalone(&WorkflowExecStandalone {
        worktree_id: None,
        repo_id: None,
        ticket_id: None,
        agent_bin: Some(agent),
        run_id_notify,
        ..params(e, body)
    });
    let run: String = conn(e)
        .query_row(
            "SELECT id FROM workflow_runs WHERE workflow_name = 'w'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    (ran.map(|r| r.all_succeeded).unwrap_or(false), run)
}

/// The rows of `step` in `run`, in the order they ran.
fn rows(e: &Env, run: &str, step: &str) -> Vec<WorkflowRunStep> {
    let mut steps: Vec<_> = crate::workflow::get_workflow_steps(&conn(e), run)
        .unwrap()
        .into_iter()
        .filter(|s| s.step_name == step)
        .collect();
    steps.sort_by_key(|s| s.retry_count);
    steps
}

fn worker(e: &Env) {
    write(e, "agents/worker.md", "---\nrole: actor\n---\nWork.\n");
}

#[test]
fn one_stop_then_success_completes_and_shows_the_stop_as_continued() {
    let e = env();
    worker(&e);
    let stubs = tempfile::tempdir().unwrap();
    let agent = stub_agent(
        stubs.path(),
        &Stub {
            stops: 1,
            messages: 0,
            touch: None,
        },
    );
    let (succeeded, run) = run_with(&e, "call worker { retries = 2 max_turns = 1 }", agent);
    assert!(succeeded, "the step goes on after its first stop");

    let attempts = rows(&e, &run, "worker");
    assert_eq!(attempts.len(), 2, "one stop and one success");
    assert_eq!(
        attempts[0].failure_cause,
        Some(StepFailureCause::TurnLimit { turns: 1, limit: 1 }),
        "the cause is kept on the stopped attempt"
    );
    assert_eq!(attempts[1].status, WorkflowStepStatus::Completed);
    let all = crate::workflow::get_workflow_steps(&conn(&e), &run).unwrap();
    assert_eq!(turn_limit::continued_after(&attempts[0], &all), Some(1));
    assert_eq!(turn_limit::continued_label(1), "continued after 1 turn");
    let stop = turn_limit::stop_for_step(&conn(&e), &attempts[0].id)
        .unwrap()
        .expect("the stop is recorded");
    assert!(!stop.follows_stop);
}

#[test]
fn two_stops_in_a_row_fail_with_retries_left_and_say_nothing_changed() {
    let e = env();
    worker(&e);
    commit_worktree(&e);
    let stubs = tempfile::tempdir().unwrap();
    let agent = stub_agent(
        stubs.path(),
        &Stub {
            stops: 9,
            messages: 0,
            touch: None,
        },
    );
    let (succeeded, run) = run_with(&e, "call worker { retries = 2 max_turns = 1 }", agent);
    assert!(!succeeded);
    let attempts = rows(&e, &run, "worker");
    assert_eq!(attempts.len(), 2, "the third attempt never runs");
    let second = turn_limit::stop_for_step(&conn(&e), &attempts[1].id)
        .unwrap()
        .unwrap();
    assert!(second.follows_stop);
    assert_eq!(second.diff, Some(turn_limit::TreeDiff::default()));

    // Outside the queue the run fails with the same words, and the command with more turns.
    let cause = crate::workflow::run_failure_cause(&conn(&e), &run).unwrap();
    assert!(cause.contains("twice in a row at step worker"), "{cause}");
    assert!(cause.contains("(1 turn, limit 1)"), "{cause}");
    assert!(cause.contains(NOTHING_CHANGED), "{cause}");
    assert!(
        cause.contains(&format!(
            "conductor workflow resume {run} --from-step worker --max-turns 2"
        )),
        "{cause}"
    );
}

#[test]
fn two_stops_in_a_row_say_what_changed_between_them() {
    let e = env();
    worker(&e);
    commit_worktree(&e);
    let stubs = tempfile::tempdir().unwrap();
    let agent = stub_agent(
        stubs.path(),
        &Stub {
            stops: 9,
            messages: 0,
            touch: Some(e.ws.path().join("work.txt")),
        },
    );
    let (succeeded, run) = run_with(&e, "call worker { retries = 2 max_turns = 1 }", agent);
    assert!(!succeeded);
    let attempts = rows(&e, &run, "worker");
    let second = turn_limit::stop_for_step(&conn(&e), &attempts[1].id)
        .unwrap()
        .unwrap();
    let diff = second.diff.expect("a diff");
    assert_eq!(diff.files, 1);
    assert_eq!(diff.paths, vec!["work.txt".to_string()]);
    let cause = crate::workflow::run_failure_cause(&conn(&e), &run).unwrap();
    assert!(
        cause.contains("since the last stop: 1 file, +1 -0 (work.txt)"),
        "{cause}"
    );
}

/// Wraps `agent` so that it starts only once `go` exists.
fn gated(dir: &Path, agent: &Path, go: &Path) -> PathBuf {
    let path = dir.join("gated.sh");
    let script = format!(
        "#!/bin/sh\nwhile [ ! -e '{}' ]; do sleep 0.05; done\nexec '{}' \"$@\"\n",
        go.display(),
        agent.display()
    );
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// Gives step `step` of the run a limit as soon as the run exists, as `--max-turns` does: a
/// thread takes the run's id, sets the limit and opens the gate the agent waits at.
fn give_limit(e: &Env, step: &'static str, max_turns: u32, go: PathBuf) -> RunIdSlot {
    let slot: RunIdSlot = Arc::new((std::sync::Mutex::new(None), std::sync::Condvar::new()));
    let waiting = Arc::clone(&slot);
    let db = e.db_path.clone();
    std::thread::spawn(move || {
        let (lock, cvar) = &*waiting;
        let mut id = lock.lock().unwrap();
        while id.is_none() {
            id = cvar.wait(id).unwrap();
        }
        let run_id = id.clone().unwrap();
        drop(id);
        let conn = crate::db::open_database(&db).unwrap();
        turn_limit::set_step_turn_limit(
            &conn,
            &run_id,
            step,
            max_turns,
            turn_limit::SET_BY_PERSON,
            chrono::Utc::now(),
        )
        .unwrap();
        std::fs::write(go, "").unwrap();
    });
    slot
}

#[test]
fn a_limit_given_to_a_step_holds_for_it_and_not_for_the_step_after() {
    let e = env();
    worker(&e);
    write(&e, "agents/checker.md", "---\nrole: actor\n---\nCheck.\n");
    write(&e, "agents/waiter.md", "---\nrole: actor\n---\nWait.\n");
    let stubs = tempfile::tempdir().unwrap();
    // Every run takes 3 turns.
    let agent = stub_agent(
        stubs.path(),
        &Stub {
            stops: 0,
            messages: 3,
            touch: None,
        },
    );
    let go = stubs.path().join("go");
    let slot = give_limit(&e, "worker", 5, go.clone());
    let agent = gated(stubs.path(), &agent, &go);
    let (succeeded, run) = run_with_slot(
        &e,
        // `waiter` runs first and starts only once the limit is given, so `worker` reads it
        // after, not while the thread that gives it is still on its way.
        "call waiter { max_turns = 10 }\n call worker { max_turns = 1 }\n call checker { max_turns = 1 }",
        agent,
        Some(slot),
    );
    assert!(!succeeded, "checker keeps its own limit of 1");
    let worker = rows(&e, &run, "worker");
    assert_eq!(worker.len(), 1);
    assert_eq!(
        worker[0].status,
        WorkflowStepStatus::Completed,
        "worker had 5 turns"
    );
    let checker = rows(&e, &run, "checker");
    assert_eq!(
        checker[0].failure_cause,
        Some(StepFailureCause::TurnLimit { turns: 1, limit: 1 })
    );
}

#[test]
fn a_step_that_never_reaches_its_limit_runs_as_before() {
    let e = env();
    worker(&e);
    let stubs = tempfile::tempdir().unwrap();
    let agent = stub_agent(
        stubs.path(),
        &Stub {
            stops: 0,
            messages: 2,
            touch: None,
        },
    );
    let (succeeded, run) = run_with(&e, "call worker { retries = 2 }", agent);
    assert!(succeeded);
    let attempts = rows(&e, &run, "worker");
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].failure_cause, None);
    let stops: i64 = conn(&e)
        .query_row("SELECT COUNT(*) FROM turn_limit_stops", [], |r| r.get(0))
        .unwrap();
    assert_eq!(stops, 0, "no stop is recorded");
    let given: i64 = conn(&e)
        .query_row("SELECT COUNT(*) FROM step_turn_limits", [], |r| r.get(0))
        .unwrap();
    assert_eq!(given, 0, "no limit is given");
}
