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
    let version = "7.4.1";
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
    let version = "7.4.2";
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

    let result =
        crate::workflow::execute_workflow_standalone(&params(&e, def)).expect("the run completes");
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

    let result =
        crate::workflow::execute_workflow_standalone(&params(&e, def)).expect("the run completes");
    assert!(result.all_succeeded);
    assert_eq!(
        context_of(&e, "hook-after-iterate", "read-values").as_deref(),
        Some("/")
    );
}

/// hook-at-start (#3879): a hook called with `optional = true  on_fail = continue` whose
/// workflow fails is recorded failed (`optional` only skips a missing workflow), and the run
/// goes on and succeeds.
#[test]
fn a_failing_hook_with_on_fail_continue_is_recorded_failed_and_the_run_succeeds() {
    let version = "7.1.11";
    install_fixture_base(&base_cache_root(), version, &[]);
    let e = env(version);
    write_repo_file(
        &e,
        "workflows/hook-at-start.wf",
        &hook("hook-at-start", "broken"),
    );
    write_repo_file(
        &e,
        "scripts/broken.sh",
        "#!/bin/sh\necho 'tracker down' >&2\nexit 1\n",
    );
    let def = parent(
        " call workflow hook-at-start {\n   optional = true\n   on_fail  = continue\n }\n \
         script after { run = \"true\" }",
    );

    let result =
        crate::workflow::execute_workflow_standalone(&params(&e, def)).expect("the run completes");
    assert!(result.all_succeeded, "a failing hook must not fail the run");
    let steps = steps_of(&e, "parent");
    assert_eq!(
        status_of(&steps, "workflow:hook-at-start"),
        Some(WorkflowStepStatus::Failed),
        "{steps:?}"
    );
    assert_eq!(
        status_of(&steps, "after"),
        Some(WorkflowStepStatus::Completed),
        "{steps:?}"
    );
}

/// A repo opts into a blocking hook-at-start by ending it with FLOW_STOP: the stop reaches the
/// parent even under `on_fail = continue`, and nothing after the hook runs.
#[test]
fn a_hook_that_stops_stops_the_run_despite_on_fail_continue() {
    let version = "7.1.12";
    install_fixture_base(&base_cache_root(), version, &[]);
    let e = env(version);
    write_repo_file(
        &e,
        "workflows/hook-at-start.wf",
        &hook("hook-at-start", "refuse"),
    );
    write_repo_file(
        &e,
        "scripts/refuse.sh",
        "#!/bin/sh\necho 'FLOW_STOP: not ready' >&2\nexit 1\n",
    );
    let def = parent(
        " call workflow hook-at-start {\n   optional = true\n   on_fail  = continue\n }\n \
         script after { run = \"true\" }",
    );

    // A stopped run may come back as Ok with all_succeeded = false or as an error; the
    // assertions read the stored rows either way.
    if let Ok(result) = crate::workflow::execute_workflow_standalone(&params(&e, def)) {
        assert!(!result.all_succeeded, "a stopped hook must stop the run");
    }
    let conn = crate::db::open_database(&e.db_path).unwrap();
    let id: String = conn
        .query_row(
            "SELECT id FROM workflow_runs WHERE workflow_name = 'parent'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let run = crate::workflow::get_workflow_run(&conn, &id)
        .unwrap()
        .expect("run row");
    assert_eq!(run.status, WorkflowRunStatus::Stopped);
    let steps = steps_of(&e, "parent");
    assert_eq!(
        status_of(&steps, "workflow:hook-at-start"),
        Some(WorkflowStepStatus::Stopped),
        "{steps:?}"
    );
    assert_ne!(
        status_of(&steps, "after"),
        Some(WorkflowStepStatus::Completed),
        "{steps:?}"
    );
}

/// A script that sets `markers` (a JSON array).
fn script_marking(markers: &str) -> String {
    format!(
        "#!/bin/sh\necho '<<<FLOW_OUTPUT>>>'\n\
         echo '{{\"markers\": {markers}, \"context\": \"detect\"}}'\n\
         echo '<<<END_FLOW_OUTPUT>>>'\n"
    )
}

/// `hook-reviewers` with declared reviewers (#3899): the one detect-declared-reviewers marks
/// runs, an unmarked one doesn't, as a guarded call in `parallel` or under an `if` block, and a
/// reviewer with its own detect script still runs next to them. The reviewers that run are
/// script steps, so no test makes a model call.
#[test]
fn a_marked_declared_reviewer_runs_next_to_an_old_style_one() {
    let version = "7.1.13";
    install_fixture_base(&base_cache_root(), version, &[]);
    let e = env(version);
    write_repo_file(
        &e,
        "workflows/hook-reviewers.wf",
        &wf(
            "hook-reviewers",
            r#" script detect-declared-reviewers { run = ".conductor/scripts/detect-declared-reviewers.sh" }
 script detect-old { run = ".conductor/scripts/detect-old.sh" }
 parallel {
   fail_fast = false
   call review-unmarked-call { if = "detect-declared-reviewers.run_review_unmarked_call" }
 }
 if detect-declared-reviewers.run_review_marked {
   script review-marked { run = ".conductor/scripts/review.sh" }
 }
 if detect-declared-reviewers.run_review_unmarked {
   script review-unmarked { run = ".conductor/scripts/review.sh" }
 }
 if detect-old.has_old {
   script review-old { run = ".conductor/scripts/review.sh" }
 }"#,
        ),
    );
    write_repo_file(
        &e,
        "agents/review-unmarked-call.md",
        "---\nrole: reviewer\n---\nReview.\n",
    );
    write_repo_file(
        &e,
        "scripts/detect-declared-reviewers.sh",
        &script_marking("[\"run_review_marked\"]"),
    );
    write_repo_file(
        &e,
        "scripts/detect-old.sh",
        &script_marking("[\"has_old\"]"),
    );
    write_repo_file(&e, "scripts/review.sh", &script_saying("reviewed"));

    let def = parent(" call workflow hook-reviewers { optional = true }");
    let result =
        crate::workflow::execute_workflow_standalone(&params(&e, def)).expect("the run completes");
    assert!(result.all_succeeded);
    let steps = steps_of(&e, "hook-reviewers");
    for ran in ["review-marked", "review-old"] {
        assert_eq!(
            status_of(&steps, ran),
            Some(WorkflowStepStatus::Completed),
            "{ran}: {steps:?}"
        );
    }
    assert_eq!(
        status_of(&steps, "review-unmarked-call"),
        Some(WorkflowStepStatus::Skipped),
        "{steps:?}"
    );
    assert_eq!(status_of(&steps, "review-unmarked"), None, "{steps:?}");
}

/// The parsed base workflow `.conductor/workflows/<name>.wf`.
fn base_workflow(name: &str) -> runkon_flow::dsl::WorkflowDef {
    let path = format!(
        "{}/../.conductor/workflows/{name}.wf",
        env!("CARGO_MANIFEST_DIR")
    );
    let src = std::fs::read_to_string(&path).unwrap();
    runkon_flow::dsl::parse_workflow_str(&src, &path).unwrap()
}

/// The `call workflow hook-at-start` node among `nodes`, if any.
fn hook_at_start_in(
    nodes: &[runkon_flow::dsl::WorkflowNode],
) -> Option<&runkon_flow::dsl::CallWorkflowNode> {
    nodes.iter().find_map(|n| match n {
        runkon_flow::dsl::WorkflowNode::CallWorkflow(c) if c.workflow == "hook-at-start" => Some(c),
        _ => None,
    })
}

fn assert_optional_continue(call: &runkon_flow::dsl::CallWorkflowNode) {
    assert!(call.optional, "hook-at-start must be optional");
    assert!(
        matches!(call.on_fail, Some(runkon_flow::dsl::OnFail::Continue)),
        "hook-at-start must be on_fail = continue: {:?}",
        call.on_fail
    );
}

/// ticket-to-pr calls hook-at-start at the top level before `plan`; iterate-pr calls it under
/// `unless skip_start_hook` before the review loop (#3879).
#[test]
fn the_base_workflows_call_hook_at_start_before_the_work() {
    use runkon_flow::dsl::{Condition, WorkflowNode};

    let t2p = base_workflow("ticket-to-pr");
    let hook_at = t2p
        .body
        .iter()
        .position(|n| matches!(n, WorkflowNode::CallWorkflow(c) if c.workflow == "hook-at-start"))
        .expect("ticket-to-pr calls hook-at-start at the top level");
    let plan_at = t2p
        .body
        .iter()
        .position(|n| matches!(n, WorkflowNode::Call(c) if c.agent.label() == "plan"))
        .expect("ticket-to-pr calls plan at the top level");
    assert!(hook_at < plan_at, "hook-at-start must come before plan");
    assert_optional_continue(hook_at_start_in(&t2p.body).unwrap());

    let ipr = base_workflow("iterate-pr");
    let (unless_at, call) = ipr
        .body
        .iter()
        .enumerate()
        .find_map(|(i, n)| match n {
            WorkflowNode::Unless(u)
                if matches!(&u.condition, Condition::BoolInput { input } if input == "skip_start_hook") =>
            {
                hook_at_start_in(&u.body).map(|c| (i, c))
            }
            _ => None,
        })
        .expect("iterate-pr calls hook-at-start under `unless skip_start_hook`");
    let loop_at = ipr
        .body
        .iter()
        .position(|n| matches!(n, WorkflowNode::DoWhile(_)))
        .expect("iterate-pr has its review loop");
    assert!(
        unless_at < loop_at,
        "hook-at-start must come before the loop"
    );
    assert_optional_continue(call);
}
