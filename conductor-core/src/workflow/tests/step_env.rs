//! What a step's process knows of its run (#4153): each executor's process gets the run and the
//! step in its environment.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use super::pending_runs::{conn, env, params, write, Env};
use super::*;
use crate::workflow::execute_workflow_standalone;
use crate::workflow::step_env::{RUN_ID_ENV, STEP_ENV};
use crate::workflow::types::WorkflowExecStandalone;

/// The run and the step in the environment that `env > file` wrote.
fn run_and_step(file: &Path) -> (String, String) {
    let text = std::fs::read_to_string(file).unwrap();
    let value = |name: &str| {
        let prefix = format!("{name}=");
        let mut lines = text.lines().filter_map(|line| line.strip_prefix(&prefix));
        lines.next().unwrap_or("unset").to_string()
    };
    (value(RUN_ID_ENV), value(STEP_ENV))
}

/// The only run of `workflow`.
fn run_of(e: &Env, workflow: &str) -> String {
    let sql = "SELECT id FROM workflow_runs WHERE workflow_name = ?1";
    conn(e).query_row(sql, [workflow], |r| r.get(0)).unwrap()
}

/// The nested workflow has an input that the engine exports under the variable's own name, and
/// that names another run, as `workflow-postmortem` has.
#[test]
fn a_script_step_knows_its_own_run_and_step() {
    let e = env();
    let outer = e.ws.path().join("outer.env");
    let nested = e.ws.path().join("nested.env");
    write(
        &e,
        "workflows/child.wf",
        &format!(
            "workflow child {{\n meta {{ trigger = \"manual\" targets = [\"worktree\"] }}\n \
             inputs {{ workflow_run_id required }}\n \
             script inside {{ run = \"env > '{}'\" }}\n}}\n",
            nested.display()
        ),
    );
    let body = format!(
        "script outside {{ run = \"env > '{}'\" }}\n \
         call workflow child {{ inputs {{ workflow_run_id = \"another\" }} }}",
        outer.display()
    );
    let result = execute_workflow_standalone(&params(&e, &body)).unwrap();
    assert!(result.all_succeeded);

    let (root, child) = (run_of(&e, "w"), run_of(&e, "child"));
    assert_ne!(root, child);
    assert_eq!(run_and_step(&outer), (root, "outside".to_string()));
    assert_eq!(run_and_step(&nested), (child, "inside".to_string()));
}

/// An agent's tool calls inherit the environment of its process.
#[test]
fn an_agent_step_knows_its_run_and_step() {
    let e = env();
    write(&e, "agents/worker.md", "---\nrole: actor\n---\nWork.\n");
    let seen = e.ws.path().join("agent.env");
    let stubs = tempfile::tempdir().unwrap();
    let stub = stubs.path().join("agent.sh");
    let init = r#"{"type":"system","subtype":"init","session_id":"s1","model":"stub"}"#;
    let result = r#"{"type":"result","result":"<<<FLOW_OUTPUT>>>\n{\"markers\":[],\"context\":\"done\"}\n<<<END_FLOW_OUTPUT>>>","session_id":"s1"}"#;
    let script = format!(
        "#!/bin/sh\n/usr/bin/env > '{}'\nprintf '%s\\n' '{init}' '{result}'\n",
        seen.display()
    );
    std::fs::write(&stub, script).unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

    let ran = execute_workflow_standalone(&WorkflowExecStandalone {
        worktree_id: None,
        repo_id: None,
        ticket_id: None,
        agent_bin: Some(stub),
        ..params(&e, "call worker")
    })
    .unwrap();
    assert!(ran.all_succeeded);
    assert_eq!(run_and_step(&seen), (run_of(&e, "w"), "worker".to_string()));
}
