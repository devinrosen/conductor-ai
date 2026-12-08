//! Optional calls (`call workflow <hook> { optional = true }`, #3544): a hook point in a base
//! workflow is skipped when no layer has the target, and runs like any call when one does.
//!
//! Like `pipeline_base`, every test pins its own base version and installs a fixture base into
//! the cache, so nothing touches the network and no test makes a model call.

use std::os::unix::fs::PermissionsExt;

use super::*;
use crate::pipeline::base_cache_root;
use crate::pipeline::resolve::install_fixture_base;
use crate::workflow::{smoke_run_workflow, SmokeResult};

struct Env {
    _tmp: tempfile::NamedTempFile,
    db_path: std::path::PathBuf,
    ws: tempfile::TempDir,
}

/// A repo whose `.conductor/` holds nothing but a pin to `version` (an uncached version
/// means no base at all, which `install_fixture_base` callers avoid).
fn env(version: &str) -> Env {
    let (tmp, db_path) = make_standalone_db();
    let ws = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(ws.path().join(".conductor")).unwrap();
    std::fs::write(
        ws.path().join(".conductor/pipeline.toml"),
        format!("base = \"{version}\"\n"),
    )
    .unwrap();
    Env {
        _tmp: tmp,
        db_path,
        ws,
    }
}

fn write_repo_file(e: &Env, rel: &str, content: &str) {
    let path = e.ws.path().join(".conductor").join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, content).unwrap();
    if rel.starts_with("scripts/") {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// A script that prints `word` as its context.
fn script_saying(word: &str) -> String {
    format!(
        "#!/bin/sh\necho '<<<FLOW_OUTPUT>>>'\n\
         echo '{{\"markers\": [], \"context\": \"{word}\"}}'\necho '<<<END_FLOW_OUTPUT>>>'\n"
    )
}

fn wf(name: &str, body: &str) -> String {
    format!(
        "workflow {name} {{\n meta {{ trigger = \"manual\" targets = [\"worktree\"] }}\n{body}\n}}\n"
    )
}

/// A hook workflow that runs one script, `scripts/<script>.sh`.
fn hook(name: &str, script: &str) -> String {
    wf(
        name,
        &format!(" script {script} {{ run = \".conductor/scripts/{script}.sh\" }}"),
    )
}

/// The parent: an optional hook call, then a script step that always runs.
const PARENT_BODY: &str =
    " call workflow hook-before-push { optional = true }\n script after { run = \"true\" }";

fn parent(body: &str) -> runkon_flow::dsl::WorkflowDef {
    runkon_flow::dsl::parse_workflow_str(&wf("parent", body), "<test>").unwrap()
}

fn params(e: &Env, def: runkon_flow::dsl::WorkflowDef) -> WorkflowExecStandalone {
    let ws = e.ws.path().to_str().unwrap().to_string();
    WorkflowExecStandalone {
        db_path: Some(e.db_path.clone()),
        ..WorkflowExecStandalone::new(
            Config::default(),
            def,
            ws.clone(),
            ws,
            WorkflowExecConfig::default(),
        )
    }
}

/// `(step_name, status)` of every step of the run of workflow `workflow`, in order.
fn steps_of(e: &Env, workflow: &str) -> Vec<(String, WorkflowStepStatus)> {
    let conn = crate::db::open_database(&e.db_path).unwrap();
    let id: String = conn
        .query_row(
            "SELECT id FROM workflow_runs WHERE workflow_name = ?1",
            [workflow],
            |r| r.get(0),
        )
        .unwrap();
    crate::workflow::get_workflow_steps(&conn, &id)
        .unwrap()
        .into_iter()
        .map(|s| (s.step_name.clone(), s.status))
        .collect()
}

fn status_of(steps: &[(String, WorkflowStepStatus)], name: &str) -> Option<WorkflowStepStatus> {
    steps
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, s)| s.clone())
}

#[test]
fn an_unfilled_hook_is_skipped_and_the_run_succeeds() {
    let version = "7.1.1";
    install_fixture_base(&base_cache_root(), version, &[]);
    let e = env(version);

    let result = crate::workflow::execute_workflow_standalone(&params(&e, parent(PARENT_BODY)))
        .expect("the run completes");
    assert!(result.all_succeeded);

    let steps = steps_of(&e, "parent");
    assert_eq!(
        status_of(&steps, "workflow:hook-before-push"),
        Some(WorkflowStepStatus::Skipped),
        "{steps:?}"
    );
    assert_eq!(
        status_of(&steps, "after"),
        Some(WorkflowStepStatus::Completed),
        "{steps:?}"
    );
}

#[test]
fn a_hook_in_the_repo_runs() {
    let version = "7.1.2";
    install_fixture_base(&base_cache_root(), version, &[]);
    let e = env(version);
    write_repo_file(
        &e,
        "workflows/hook-before-push.wf",
        &hook("hook-before-push", "mine"),
    );
    write_repo_file(&e, "scripts/mine.sh", &script_saying("repo"));

    let result = crate::workflow::execute_workflow_standalone(&params(&e, parent(PARENT_BODY)))
        .expect("the run completes");
    assert!(result.all_succeeded);
    let steps = steps_of(&e, "hook-before-push");
    assert_eq!(
        status_of(&steps, "mine"),
        Some(WorkflowStepStatus::Completed),
        "{steps:?}"
    );
}

#[test]
fn a_hook_only_in_the_pinned_base_runs() {
    let version = "7.1.3";
    install_fixture_base(
        &base_cache_root(),
        version,
        &[
            (
                "workflows/hook-before-push.wf",
                &hook("hook-before-push", "from-base"),
            ),
            ("scripts/from-base.sh", &script_saying("base")),
        ],
    );
    let e = env(version);

    let result = crate::workflow::execute_workflow_standalone(&params(&e, parent(PARENT_BODY)))
        .expect("the run completes");
    assert!(result.all_succeeded);
    let steps = steps_of(&e, "hook-before-push");
    assert_eq!(
        status_of(&steps, "from-base"),
        Some(WorkflowStepStatus::Completed),
        "{steps:?}"
    );
}

#[test]
fn a_repo_hook_shadows_the_base_hook() {
    let version = "7.1.4";
    install_fixture_base(
        &base_cache_root(),
        version,
        &[
            (
                "workflows/hook-before-push.wf",
                &hook("hook-before-push", "from-base"),
            ),
            ("scripts/from-base.sh", &script_saying("base")),
        ],
    );
    let e = env(version);
    write_repo_file(
        &e,
        "workflows/hook-before-push.wf",
        &hook("hook-before-push", "from-repo"),
    );
    write_repo_file(&e, "scripts/from-repo.sh", &script_saying("repo"));

    let result = crate::workflow::execute_workflow_standalone(&params(&e, parent(PARENT_BODY)))
        .expect("the run completes");
    assert!(result.all_succeeded);
    let steps = steps_of(&e, "hook-before-push");
    assert_eq!(
        status_of(&steps, "from-repo"),
        Some(WorkflowStepStatus::Completed),
        "{steps:?}"
    );
    assert_eq!(status_of(&steps, "from-base"), None, "{steps:?}");
}

#[test]
fn an_invalid_hook_file_fails_the_step_instead_of_skipping_it() {
    let version = "7.1.5";
    install_fixture_base(&base_cache_root(), version, &[]);
    let e = env(version);
    write_repo_file(
        &e,
        "workflows/hook-before-push.wf",
        "workflow hook-before-push { this is not valid",
    );

    let outcome = crate::workflow::execute_workflow_standalone(&params(&e, parent(PARENT_BODY)));
    // Either the engine reports a failed result or the call errors; what matters is that the
    // hook was not skipped and the step after it did not run.
    if let Ok(result) = &outcome {
        assert!(!result.all_succeeded, "a broken hook must fail the run");
    }
    let steps = steps_of(&e, "parent");
    assert_ne!(
        status_of(&steps, "workflow:hook-before-push"),
        Some(WorkflowStepStatus::Skipped),
        "{steps:?}"
    );
    assert_ne!(
        status_of(&steps, "after"),
        Some(WorkflowStepStatus::Completed),
        "{steps:?}"
    );
}

#[test]
fn an_optional_call_of_a_missing_agent_is_skipped() {
    let version = "7.1.6";
    install_fixture_base(&base_cache_root(), version, &[]);
    let e = env(version);
    let def = parent(" call hook-agent { optional = true }\n script after { run = \"true\" }");

    let result = crate::workflow::execute_workflow_standalone(&params(&e, def))
        .expect("the run completes without a model call");
    assert!(result.all_succeeded);
    let steps = steps_of(&e, "parent");
    assert_eq!(
        status_of(&steps, "hook-agent"),
        Some(WorkflowStepStatus::Skipped),
        "{steps:?}"
    );
}

#[test]
fn a_dry_run_smoke_with_an_unfilled_hook_passes() {
    let version = "7.1.7";
    install_fixture_base(&base_cache_root(), version, &[]);
    let e = env(version);
    let def = parent(
        " call workflow hook-before-push { optional = true }\n call hook-agent { optional = true }\n \
         script after { run = \"true\" }",
    );

    let outcome = smoke_run_workflow(params(&e, def));
    assert!(
        matches!(outcome.result, SmokeResult::Passed { stopped_at: None }),
        "{:?}",
        outcome.result
    );
}

#[test]
fn a_dry_run_smoke_runs_a_filled_hook() {
    let version = "7.1.8";
    install_fixture_base(&base_cache_root(), version, &[]);
    let e = env(version);
    write_repo_file(
        &e,
        "workflows/hook-before-push.wf",
        &hook("hook-before-push", "mine"),
    );
    write_repo_file(&e, "scripts/mine.sh", &script_saying("repo"));

    let outcome = smoke_run_workflow(params(&e, parent(PARENT_BODY)));
    assert!(
        matches!(outcome.result, SmokeResult::Passed { .. }),
        "{:?}",
        outcome.result
    );
    // The hook ran as a child run (script steps are skipped in a smoke, but it is recorded).
    assert!(steps_of(&e, "hook-before-push")
        .iter()
        .any(|(n, _)| n == "mine"));
}

/// The context of step `step` in the run of workflow `workflow`.
fn context_of(e: &Env, workflow: &str, step: &str) -> Option<String> {
    let conn = crate::db::open_database(&e.db_path).unwrap();
    let id: String = conn
        .query_row(
            "SELECT id FROM workflow_runs WHERE workflow_name = ?1",
            [workflow],
            |r| r.get(0),
        )
        .unwrap();
    crate::workflow::get_workflow_steps(&conn, &id)
        .unwrap()
        .into_iter()
        .find(|s| s.step_name == step)
        .and_then(|s| s.context_out)
}

/// A hook-after-iterate that declares two caller values (#3620) with `default = ""` and
/// prints them as `<verify_result>/<review_verdict>`.
fn hook_reading_caller_values(e: &Env) {
    write_repo_file(
        e,
        "workflows/hook-after-iterate.wf",
        &wf(
            "hook-after-iterate",
            r#" inputs {
   verify_result default = ""
   review_verdict default = ""
 }
 script read-values {
   run = ".conductor/scripts/read-values.sh"
   env = {
     V = "{{verify_result}}"
     R = "{{review_verdict}}"
   }
 }"#,
        ),
    );
    write_repo_file(
        e,
        "scripts/read-values.sh",
        "#!/bin/sh\necho '<<<FLOW_OUTPUT>>>'\n\
         printf '{\"markers\": [], \"context\": \"%s/%s\"}\\n' \"$V\" \"$R\"\n\
         echo '<<<END_FLOW_OUTPUT>>>'\n",
    );
}

#[test]
fn a_hook_reads_caller_values_passed_as_inputs() {
    let version = "7.1.9";
    install_fixture_base(&base_cache_root(), version, &[]);
    let e = env(version);
    hook_reading_caller_values(&e);
    // Stands in for hook-context.sh: exports hook_* strings the call passes on.
    write_repo_file(
        &e,
        "scripts/caller-values.sh",
        "#!/bin/sh\necho '<<<FLOW_OUTPUT>>>'\n\
         echo '{\"markers\": [], \"context\": \"values\", \"hook_verify_result\": \"passed\", \
         \"hook_review_verdict\": \"approved\"}'\n\
         echo '<<<END_FLOW_OUTPUT>>>'\n",
    );
    let def = parent(
        r#" script caller-values { run = ".conductor/scripts/caller-values.sh" }
 call workflow hook-after-iterate {
   optional = true
   inputs {
     verify_result  = "{{hook_verify_result}}"
     review_verdict = "{{hook_review_verdict}}"
   }
 }"#,
    );

    let result = crate::workflow::execute_workflow_standalone(&params(&e, def))
        .expect("the run completes");
    assert!(result.all_succeeded);
    let steps = steps_of(&e, "hook-after-iterate");
    assert_eq!(
        status_of(&steps, "read-values"),
        Some(WorkflowStepStatus::Completed),
        "{steps:?}"
    );
    assert_eq!(
        context_of(&e, "hook-after-iterate", "read-values").as_deref(),
        Some("passed/approved")
    );
}

#[test]
fn a_hook_called_without_inputs_runs_on_its_defaults() {
    let version = "7.1.10";
    install_fixture_base(&base_cache_root(), version, &[]);
    let e = env(version);
    hook_reading_caller_values(&e);
    let def = parent(" call workflow hook-after-iterate { optional = true }");

    let result = crate::workflow::execute_workflow_standalone(&params(&e, def))
        .expect("the run completes");
    assert!(result.all_succeeded);
    assert_eq!(
        context_of(&e, "hook-after-iterate", "read-values").as_deref(),
        Some("/")
    );
}
