//! A step whose output is corrected in one Claude session (runkon/runkon#503), run through the
//! engine and conductor's adapter with a stub agent: each `result` of a resumed session reports
//! the session's cost so far, so the step, its agent run and the run's total record the last one.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use super::pending_runs::{conn, env, params, write, Env};
use super::*;
use crate::workflow::execute_workflow_standalone;
use crate::workflow::types::WorkflowExecStandalone;

const INIT: &str = r#"{"type":"system","subtype":"init","session_id":"s1","model":"stub"}"#;

/// A `result` of session `s1` that reports `cost` as the session's cost so far. Without
/// `summary` its output fails the `summary` schema, so runkon resumes the session to correct it.
fn result(cost: &str, summary: bool) -> String {
    let fields = if summary {
        r#",\"summary\":\"done\""#
    } else {
        ""
    };
    format!(
        r#"{{"type":"result","subtype":"success","result":"<<<FLOW_OUTPUT>>>\n{{\"markers\":[],\"context\":\"done\"{fields}}}\n<<<END_FLOW_OUTPUT>>>","session_id":"s1","total_cost_usd":{cost}}}"#
    )
}

/// A stub agent in `dir` whose runs, counted in `dir/count`, all print session `s1` and report
/// the session's cost as $5.70, $5.80 and then $5.99. Only the third output is valid.
fn stub_agent(dir: &Path) -> PathBuf {
    let path = dir.join("agent.sh");
    let count = dir.join("count");
    let script = format!(
        "#!/bin/sh\nn=$(cat '{count}' 2>/dev/null || echo 0)\nn=$((n+1))\necho \"$n\" > '{count}'\n\
         case \"$n\" in\n  1) r='{first}' ;;\n  2) r='{second}' ;;\n  *) r='{third}' ;;\nesac\n\
         printf '%s\\n' '{INIT}' \"$r\"\n",
        count = count.display(),
        first = result("5.70", false),
        second = result("5.80", false),
        third = result("5.99", true),
    );
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn runs_of(dir: &Path) -> u32 {
    std::fs::read_to_string(dir.join("count"))
        .map(|s| s.trim().parse().unwrap_or(0))
        .unwrap_or(0)
}

/// Runs `call worker { output = "summary" }` with the stub; returns whether it succeeded and
/// the run's id.
fn run_corrected(e: &Env, agent: PathBuf) -> (bool, String) {
    write(e, "agents/worker.md", "---\nrole: actor\n---\nWork.\n");
    write(e, "schemas/summary.yaml", "fields:\n  summary: string\n");
    let ran = execute_workflow_standalone(&WorkflowExecStandalone {
        worktree_id: None,
        repo_id: None,
        ticket_id: None,
        agent_bin: Some(agent),
        ..params(e, "call worker { output = \"summary\" }")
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

fn assert_cost(what: &str, cost: Option<f64>) {
    let cost = cost.unwrap_or_else(|| panic!("{what} has no cost"));
    assert!((cost - 5.99).abs() < 1e-9, "{what}: {cost}");
}

/// The worker step's row in `run`, its recorded cost and its agent run's cost.
fn step_and_run_cost(e: &Env, run: &str) -> (WorkflowRunStep, Option<f64>, Option<f64>) {
    let steps: Vec<_> = crate::workflow::get_workflow_steps(&conn(e), run)
        .unwrap()
        .into_iter()
        .filter(|s| s.step_name == "worker")
        .collect();
    assert_eq!(steps.len(), 1, "one attempt, corrected in its session");
    let step = steps.into_iter().next().unwrap();
    let child = step
        .child_run_id
        .clone()
        .expect("the step has an agent run");
    let cost: Option<f64> = conn(e)
        .query_row(
            "SELECT cost_usd FROM agent_runs WHERE id = ?1",
            [&child],
            |r| r.get(0),
        )
        .unwrap();
    let step_cost: Option<f64> = conn(e)
        .query_row(
            "SELECT cost_usd FROM workflow_run_steps WHERE id = ?1",
            [&step.id],
            |r| r.get(0),
        )
        .unwrap();
    (step, step_cost, cost)
}

#[test]
fn three_results_in_one_session_record_the_last_cost_on_the_agent_run_and_the_step() {
    let e = env();
    let stubs = tempfile::tempdir().unwrap();
    let (succeeded, run) = run_corrected(&e, stub_agent(stubs.path()));
    assert!(succeeded, "the second correction's output is valid");
    assert_eq!(runs_of(stubs.path()), 3, "one run and two corrections");

    let (step, step_cost, agent_run_cost) = step_and_run_cost(&e, &run);
    assert_eq!(step.status, WorkflowStepStatus::Completed);
    assert_cost("the agent run", agent_run_cost);
    assert_cost("the workflow step", step_cost);
}

#[test]
fn the_runs_total_the_cost_cap_reads_counts_the_corrected_step_once() {
    let e = env();
    let stubs = tempfile::tempdir().unwrap();
    let (succeeded, run) = run_corrected(&e, stub_agent(stubs.path()));
    assert!(succeeded);

    let c = conn(&e);
    assert_cost(
        "the run's total (queue cost cap)",
        Some(crate::queue::cost::run_cost(&c, &run).unwrap()),
    );
    assert_cost(
        "the run tree's cost (run-stats)",
        crate::workflow::run_stats::tree_cost(&c, &run).unwrap(),
    );
}
