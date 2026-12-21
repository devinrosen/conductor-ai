//! `[queue] give_back_slot_after` (#4152): two runs share one agent slot. Each runs through the
//! real agent executor, with a stub agent that reports one tool call on its stdout as the Claude
//! runtime's stream-json, so the tool calls reach the engine the way a real agent's do.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use runkon_pool::{PoolKey, PoolSpec, SchemaStore, SqlitePoolStore};

use super::*;
use crate::queue::assignments::Runs;
use crate::queue::runkon::item::AGENT_POOL;
use crate::workflow::execute_workflow_standalone;
use crate::workflow::types::WorkflowExecStandalone;

/// A stub agent. It prints the stream-json of a session with one tool call. The first run's
/// stub keeps that call open until the second run's stub has started, or `wait_secs` passed.
/// Files in `marks` say what happened: `a_in_call`, `a_call_ended`, `b_started`, and in `b_saw`
/// whether the first run's call was still open when the second run's agent started.
fn write_stub(path: &Path, marks: &Path, first: bool, wait_secs: u32) {
    let m = marks.display();
    let init = r#"{"type":"system","subtype":"init","session_id":"s1","model":"stub"}"#;
    let tool_use = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{}}]}}"#;
    let tool_result = r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"ok"}]}}"#;
    let result = r#"{"type":"result","result":"<<<FLOW_OUTPUT>>>\n{\"markers\":[],\"context\":\"done\"}\n<<<END_FLOW_OUTPUT>>>","session_id":"s1"}"#;
    let body = if first {
        // Polls every 0.2s.
        let polls = wait_secs * 5;
        format!(
            "#!/bin/sh\n\
             printf '%s\\n' '{init}'\n\
             printf '%s\\n' '{tool_use}'\n\
             : > '{m}/a_in_call'\n\
             i=0\n\
             while [ $i -lt {polls} ] && [ ! -e '{m}/b_started' ]; do\n\
             \x20 /bin/sleep 0.2\n\
             \x20 i=$((i + 1))\n\
             done\n\
             : > '{m}/a_call_ended'\n\
             printf '%s\\n' '{tool_result}'\n\
             printf '%s\\n' '{result}'\n"
        )
    } else {
        format!(
            "#!/bin/sh\n\
             if [ -e '{m}/a_call_ended' ]; then echo after > '{m}/b_saw'; \
             else echo during > '{m}/b_saw'; fi\n\
             : > '{m}/b_started'\n\
             printf '%s\\n' '{init}'\n\
             printf '%s\\n' '{result}'\n"
        )
    };
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A directory to run in, with the agent `worker` and, when `give_back` says so,
/// `[queue] give_back_slot_after`.
fn working_dir(give_back: Option<&str>) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let conductor = dir.path().join(".conductor");
    std::fs::create_dir_all(conductor.join("agents")).unwrap();
    std::fs::write(
        conductor.join("agents/worker.md"),
        "---\nrole: actor\n---\nWork.\n",
    )
    .unwrap();
    if let Some(after) = give_back {
        std::fs::write(
            conductor.join("pipeline.toml"),
            format!("[queue]\ngive_back_slot_after = \"{after}\"\n"),
        )
        .unwrap();
    }
    dir
}

/// A run of `call worker` in `dir` with `agent` as its agent, taking its place in the agent pool.
/// It has no worktree, repo or ticket, so it waits for a place in its own process.
fn params(db: &Path, dir: &Path, agent: PathBuf) -> WorkflowExecStandalone {
    let def = runkon_flow::dsl::parse_workflow_str(
        "workflow w {\n meta { trigger = \"manual\" targets = [\"worktree\"] }\n call worker\n}\n",
        "<test>",
    )
    .unwrap();
    let path = dir.to_str().unwrap().to_string();
    WorkflowExecStandalone {
        db_path: Some(db.to_path_buf()),
        started_by: Runs::Queue,
        agent_bin: Some(agent),
        ..WorkflowExecStandalone::new(
            Config::default(),
            def,
            path.clone(),
            path,
            WorkflowExecConfig {
                agent_pool: Some(PoolKey::new(AGENT_POOL)),
                poll_interval: Duration::from_millis(100),
                ..WorkflowExecConfig::default()
            },
        )
    }
}

/// What the second run's agent saw when it started: `during` the first run's long tool call,
/// or `after` it.
fn second_agent_starts(give_back: Option<&str>, first_waits_secs: u32) -> String {
    let (_db_file, db) = make_standalone_db();
    // One place in the agent pool. The queue creates the pool tables, not conductor's
    // migrations.
    SqlitePoolStore::open(&db, Vec::new())
        .unwrap()
        .migrate()
        .unwrap();
    SqlitePoolStore::open(&db, vec![PoolSpec::new(AGENT_POOL, 1)]).unwrap();

    let marks = tempfile::tempdir().unwrap();
    let stubs = tempfile::tempdir().unwrap();
    let (stub_a, stub_b) = (stubs.path().join("a.sh"), stubs.path().join("b.sh"));
    write_stub(&stub_a, marks.path(), true, first_waits_secs);
    write_stub(&stub_b, marks.path(), false, 0);
    let (dir_a, dir_b) = (working_dir(give_back), working_dir(give_back));
    let first = params(&db, dir_a.path(), stub_a);
    let second = params(&db, dir_b.path(), stub_b);

    std::thread::scope(|scope| {
        let a = scope.spawn(move || execute_workflow_standalone(&first));
        // The second run starts once the first one's agent is in its tool call.
        let deadline = Instant::now() + Duration::from_secs(60);
        while !marks.path().join("a_in_call").exists() && !a.is_finished() {
            assert!(Instant::now() < deadline, "the first agent never started");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!a.is_finished(), "the first run ended before its tool call");
        let b = scope.spawn(move || execute_workflow_standalone(&second));
        let a = a.join().unwrap().expect("the first run");
        let b = b.join().unwrap().expect("the second run");
        assert!(a.all_succeeded, "the first run completes");
        assert!(b.all_succeeded, "the second run completes");
    });
    std::fs::read_to_string(marks.path().join("b_saw"))
        .expect("the second agent started")
        .trim()
        .to_string()
}

/// With the setting on and one agent slot, the second run's agent starts while the first one's
/// agent waits for a long tool call. The first call stays open until then, for up to 40s: the
/// first run gives its place back after the real 10s minimum.
#[test]
fn the_second_agent_starts_during_the_first_ones_long_tool_call() {
    assert_eq!(second_agent_starts(Some("10s"), 40), "during");
}

/// Without the setting, the first run keeps its place for its whole step: the second agent
/// starts only after the first one's tool call ended.
#[test]
fn without_the_setting_the_second_agent_waits_for_the_first_step() {
    assert_eq!(second_agent_starts(None, 3), "after");
}
