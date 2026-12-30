//! A child whose `worktree_id` or `ticket_id` input has no value (#4630): the engine leaves
//! the input out (runkon#508), and the child runner refuses the child instead of running it in
//! the parent's worktree or on the parent's ticket. Both executors that start a child are
//! covered: `call workflow` with a parent variable that has no value, and `foreach` with an
//! item that has no such key.
//!
//! Like `hooks`, every test pins its own base version and installs a fixture base into the
//! cache, so nothing touches the network and no test makes a model call.

use super::*;
use crate::pipeline::base_cache_root;
use crate::pipeline::resolve::install_fixture_base;

struct Env {
    _tmp: TestDb,
    db_path: std::path::PathBuf,
    ws: tempfile::TempDir,
}

/// A repo with a pin to `version` and the workflow `child`, which declares `worktree_id` and
/// `ticket_id` with an empty default, so only the refusal keeps it off the parent's target.
fn env(version: &str) -> Env {
    install_fixture_base(&base_cache_root(), version, &[]);
    let (tmp, db_path) = make_standalone_db();
    let ws = tempfile::tempdir().unwrap();
    let conductor = ws.path().join(".conductor");
    std::fs::create_dir_all(conductor.join("workflows")).unwrap();
    std::fs::write(
        conductor.join("pipeline.toml"),
        format!("base = \"{version}\"\n"),
    )
    .unwrap();
    std::fs::write(
        conductor.join("workflows/child.wf"),
        wf(
            "child",
            " inputs {\n  worktree_id default = \"\"\n  ticket_id default = \"\"\n }\n \
             script ran { run = \"true\" }",
        ),
    )
    .unwrap();
    Env {
        _tmp: tmp,
        db_path,
        ws,
    }
}

fn wf(name: &str, body: &str) -> String {
    format!(
        "workflow {name} {{\n meta {{ trigger = \"manual\" targets = [\"worktree\"] }}\n{body}\n}}\n"
    )
}

/// Run `parent` in worktree `w1` of `make_standalone_db`, assert that it fails, and return
/// its error texts: the run's error, or its steps' results and errors.
fn run_parent(e: &Env, body: &str) -> String {
    let def = runkon_flow::dsl::parse_workflow_str(&wf("parent", body), "<test>").unwrap();
    let ws = e.ws.path().to_str().unwrap().to_string();
    let params = WorkflowExecStandalone {
        db_path: Some(e.db_path.clone()),
        worktree_id: Some("w1".to_string()),
        repo_id: Some("r1".to_string()),
        ..WorkflowExecStandalone::new(
            Config::default(),
            def,
            ws.clone(),
            ws,
            WorkflowExecConfig::default(),
        )
    };
    match crate::workflow::execute_workflow_standalone(&params) {
        Ok(result) => {
            assert!(!result.all_succeeded, "the parent must fail");
            let conn = crate::db::open_database(&e.db_path).unwrap();
            let id: String = conn
                .query_row(
                    "SELECT id FROM workflow_runs WHERE workflow_name = 'parent'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            crate::workflow::get_workflow_steps(&conn, &id)
                .unwrap()
                .into_iter()
                .flat_map(|s| [s.result_text, s.step_error, s.context_out])
                .flatten()
                .collect::<Vec<_>>()
                .join("\n")
        }
        Err(err) => err.to_string(),
    }
}

/// No run of `child` exists: not in the parent's worktree, not anywhere.
fn assert_no_child_run(e: &Env) {
    let conn = crate::db::open_database(&e.db_path).unwrap();
    let children: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM workflow_runs WHERE workflow_name = 'child'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(children, 0, "the child must never run");
}

#[test]
fn call_workflow_with_an_unset_worktree_id_is_refused() {
    let e = env("7.9.1");
    let err = run_parent(
        &e,
        " call workflow child { inputs { worktree_id = \"{{item_worktree}}\" } }",
    );
    assert!(
        err.contains("input worktree_id has no value") && err.contains("{{item_worktree}}"),
        "{err}"
    );
    assert_no_child_run(&e);
}

#[test]
fn call_workflow_with_an_unset_ticket_id_is_refused() {
    let e = env("7.9.2");
    let err = run_parent(
        &e,
        " call workflow child { inputs { ticket_id = \"{{child_ticket}}\" } }",
    );
    assert!(
        err.contains("input ticket_id has no value") && err.contains("{{child_ticket}}"),
        "{err}"
    );
    assert_no_child_run(&e);
}

/// The one fan-out item (repo `r1`) of the parent's `foreach` failed without a child run.
fn assert_item_failed_without_a_child(e: &Env) {
    let conn = crate::db::open_database(&e.db_path).unwrap();
    let (status, child): (String, Option<String>) = conn
        .query_row(
            "SELECT status, child_run_id FROM workflow_run_step_fan_out_items WHERE item_id = 'r1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "failed");
    // The engine marks the item `dispatching` before it asks for the child and keeps that
    // marker when no run comes of it; any other value would be a run id.
    assert!(
        matches!(child.as_deref(), None | Some("dispatching")),
        "the item must have no child run: {child:?}"
    );
}

#[test]
fn foreach_item_without_a_worktree_key_is_refused() {
    let e = env("7.9.3");
    run_parent(
        &e,
        " foreach each { over = repos max_parallel = 1 workflow = \"child\" \
         inputs = { worktree_id = \"{{item.worktree_id}}\" } }",
    );
    assert_item_failed_without_a_child(&e);
    assert_no_child_run(&e);
}

#[test]
fn foreach_item_without_a_ticket_key_is_refused() {
    let e = env("7.9.4");
    run_parent(
        &e,
        " foreach each { over = repos max_parallel = 1 workflow = \"child\" \
         inputs = { ticket_id = \"{{item.ticket_id}}\" } }",
    );
    assert_item_failed_without_a_child(&e);
    assert_no_child_run(&e);
}
