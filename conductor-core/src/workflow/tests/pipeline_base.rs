//! Layered pipeline resolution (#3543): a run looks workflows, scripts, agents, snippets and
//! schemas up in the worktree, the repo, then the pinned base's cache; records the base on its
//! row; and keeps it for children and resumes whatever `pipeline.toml` says later.
//!
//! Every test pins its own base version (the cache lives under the test binary's
//! `CONDUCTOR_HOME`, shared by the tests of the binary) and installs a fixture base into it, so
//! nothing touches the network.

use std::os::unix::fs::PermissionsExt;

use super::*;
use crate::pipeline::resolve::install_fixture_base;
use crate::pipeline::{base_cache_root, FetchPolicy, RunPipeline};
use crate::workflow::{smoke_run_workflow, SmokeResult};

struct Env {
    _tmp: tempfile::NamedTempFile,
    db_path: std::path::PathBuf,
    ws: tempfile::TempDir,
}

/// A repo whose `.conductor/` holds nothing but the pin.
fn env(version: &str) -> Env {
    let (tmp, db_path) = make_standalone_db();
    let ws = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(ws.path().join(".conductor")).unwrap();
    set_pin(&ws, version);
    Env {
        _tmp: tmp,
        db_path,
        ws,
    }
}

fn set_pin(ws: &tempfile::TempDir, version: &str) {
    std::fs::write(
        ws.path().join(".conductor/pipeline.toml"),
        format!("base = \"{version}\"\n"),
    )
    .unwrap();
}

fn write_repo_file(ws: &tempfile::TempDir, rel: &str, content: &str) {
    let path = ws.path().join(".conductor").join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, content).unwrap();
    if rel.starts_with("scripts/") {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

const OK_SCRIPT: &str = "#!/bin/sh\necho '<<<FLOW_OUTPUT>>>'\n\
    echo '{\"markers\": [], \"context\": \"ok\"}'\necho '<<<END_FLOW_OUTPUT>>>'\n";

fn wf(name: &str, body: &str) -> String {
    format!(
        "workflow {name} {{\n meta {{ trigger = \"manual\" targets = [\"worktree\"] }}\n{body}\n}}\n"
    )
}

/// A base whose workflow, child workflow, script, agent, snippet and schema exist only there.
fn install_full_base(version: &str) -> String {
    install_fixture_base(
        &base_cache_root(),
        version,
        &[
            (
                "workflows/base-parent.wf",
                &wf("base-parent", " call workflow base-child"),
            ),
            (
                "workflows/base-child.wf",
                &wf(
                    "base-child",
                    " script prep { run = \".conductor/scripts/base-script.sh\" }\n \
                     call base-agent { output = \"base-schema\" with = [\"base-snippet\"] }",
                ),
            ),
            ("scripts/base-script.sh", OK_SCRIPT),
            (
                "agents/base-agent.md",
                "---\nrole: actor\n---\n\nbase version\n",
            ),
            ("prompts/base-snippet.md", "A base snippet.\n"),
            ("schemas/base-schema.yaml", "fields:\n  summary: string\n"),
        ],
    )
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

fn load(e: &Env, name: &str) -> runkon_flow::dsl::WorkflowDef {
    let ws = e.ws.path().to_str().unwrap();
    crate::workflow::load_def_by_name(ws, ws, name).expect("workflow loads from the layers")
}

/// The recorded pipeline of the (single) run of a workflow.
fn recorded(e: &Env, workflow: &str) -> Option<crate::workflow::RecordedPipeline> {
    let conn = crate::db::open_database(&e.db_path).unwrap();
    let id: String = conn
        .query_row(
            "SELECT id FROM workflow_runs WHERE workflow_name = ?1",
            [workflow],
            |r| r.get(0),
        )
        .unwrap();
    crate::workflow::get_workflow_run_pipeline(&conn, &id).unwrap()
}

#[test]
fn a_repo_with_only_the_pin_runs_a_base_only_pipeline_and_records_the_base() {
    let version = "7.0.1";
    let sha = install_full_base(version);
    let e = env(version);

    // The top-level workflow itself comes from the base.
    let def = load(&e, "base-parent");
    let outcome = smoke_run_workflow(params(&e, def));
    let SmokeResult::Passed {
        stopped_at: Some(point),
    } = &outcome.result
    else {
        panic!(
            "expected a pass at the child's agent, got {:?}",
            outcome.result
        );
    };
    // The child workflow, its script, agent, snippet and schema all resolved from the base.
    assert_eq!(point.workflow, "base-child");
    assert_eq!(point.step, "base-agent");

    for name in ["base-parent", "base-child"] {
        let rec = recorded(&e, name).unwrap_or_else(|| panic!("{name} recorded no base"));
        assert_eq!(rec.base_version, version, "{name}");
        assert_eq!(rec.base_sha256, sha, "{name}");
        assert!(rec.overrides.is_empty(), "{name}: {:?}", rec.overrides);
    }
}

#[test]
fn a_repo_file_shadows_the_base_file_and_is_recorded_as_an_override() {
    let version = "7.0.2";
    install_full_base(version);
    let e = env(version);
    write_repo_file(
        &e.ws,
        "agents/base-agent.md",
        "---\nrole: actor\n---\n\nrepo version\n",
    );

    let ws = e.ws.path().to_str().unwrap();
    let agent = crate::agent_config::load_agent(
        ws,
        ws,
        &crate::agent_config::AgentSpec::Name("base-agent".into()),
        None,
        &[],
    )
    .unwrap();
    assert!(agent.prompt.contains("repo version"), "{}", agent.prompt);

    let outcome = smoke_run_workflow(params(&e, load(&e, "base-parent")));
    assert!(
        matches!(outcome.result, SmokeResult::Passed { .. }),
        "{:?}",
        outcome.result
    );
    let rec = recorded(&e, "base-parent").unwrap();
    assert_eq!(rec.overrides, vec!["agents/base-agent.md".to_string()]);

    // Without the repo copy the base's agent is the one found.
    std::fs::remove_file(e.ws.path().join(".conductor/agents/base-agent.md")).unwrap();
    let agent = crate::agent_config::load_agent(
        ws,
        ws,
        &crate::agent_config::AgentSpec::Name("base-agent".into()),
        None,
        &[],
    )
    .unwrap();
    assert!(agent.prompt.contains("base version"), "{}", agent.prompt);
}

#[test]
fn a_recorded_pipeline_rebuilds_the_same_version_after_the_pin_moves() {
    let (v1, v2) = ("7.0.3", "7.0.4");
    let sha1 = install_full_base(v1);
    install_full_base(v2);
    let e = env(v1);

    let outcome = smoke_run_workflow(params(&e, load(&e, "base-parent")));
    assert!(matches!(outcome.result, SmokeResult::Passed { .. }));
    let rec = recorded(&e, "base-parent").unwrap();
    assert_eq!(rec.base_version, v1);

    // The pin moves to a second cached version.
    set_pin(&e.ws, v2);
    let now = RunPipeline::resolve(e.ws.path(), e.ws.path(), FetchPolicy::CacheOnly).unwrap();
    assert_eq!(now.base_version(), Some(v2));

    // What a child run or a resume rebuilds from the row is still the first version.
    let rebuilt = RunPipeline::from_recorded(
        Some(&rec.base_version),
        Some(&rec.base_sha256),
        e.ws.path(),
        e.ws.path(),
        FetchPolicy::CacheOnly,
    )
    .unwrap();
    assert_eq!(rebuilt.base_version(), Some(v1));
    assert_eq!(rebuilt.base_sha256(), Some(sha1.as_str()));
}

/// The #3145 slice: a step that lowers `pipeline.toml`'s pin partway through a run changes
/// neither the base the child workflow resolves from nor the version it records. A run only
/// follows a *newer* pin (#3663).
#[test]
fn a_step_lowering_the_pin_mid_run_changes_nothing_for_the_rest_of_the_run() {
    let (v1, v2) = ("7.0.6", "7.0.5");
    // The run's base has the leaf workflow and script; the older one has neither.
    install_fixture_base(
        &base_cache_root(),
        v1,
        &[
            (
                "workflows/leaf.wf",
                &wf(
                    "leaf",
                    " script leaf { run = \".conductor/scripts/leaf.sh\" }",
                ),
            ),
            ("scripts/leaf.sh", OK_SCRIPT),
        ],
    );
    install_fixture_base(&base_cache_root(), v2, &[("scripts/other.sh", OK_SCRIPT)]);
    let e = env(v1);

    let rewrite = e.ws.path().join("rewrite-pin.sh");
    std::fs::write(
        &rewrite,
        format!(
            "#!/bin/sh\nprintf 'base = \"{v2}\"\\n' > '{}/.conductor/pipeline.toml'\n{}",
            e.ws.path().display(),
            OK_SCRIPT.trim_start_matches("#!/bin/sh\n"),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&rewrite, std::fs::Permissions::from_mode(0o755)).unwrap();

    let def = runkon_flow::dsl::parse_workflow_str(
        &wf(
            "mid-run",
            &format!(
                " script rewrite {{ run = \"{}\" }}\n call workflow leaf",
                rewrite.display()
            ),
        ),
        "<test>",
    )
    .unwrap();
    let result = crate::workflow::execute_workflow_standalone(&params(&e, def))
        .expect("the run completes from the base it started with");
    assert!(result.all_succeeded);

    let pin = std::fs::read_to_string(e.ws.path().join(".conductor/pipeline.toml")).unwrap();
    assert!(pin.contains(v2), "the step really did move the pin: {pin}");
    for name in ["mid-run", "leaf"] {
        let rec = recorded(&e, name).unwrap_or_else(|| panic!("{name} recorded no base"));
        assert_eq!(rec.base_version, v1, "{name}");
    }
}

#[test]
fn validation_resolves_a_base_only_workflow_and_reports_a_missing_child() {
    let version = "7.0.7";
    install_full_base(version);
    let e = env(version);
    let ws = e.ws.path().to_str().unwrap();
    let bots = std::collections::HashSet::new();

    let entry = crate::workflow::validate_single(ws, ws, &load(&e, "base-parent"), &bots);
    assert!(entry.errors.is_empty(), "{:?}", entry.errors);

    let orphan = runkon_flow::dsl::parse_workflow_str(
        &wf("orphan", " call workflow no-such-child"),
        "<test>",
    )
    .unwrap();
    let entry = crate::workflow::validate_single(ws, ws, &orphan, &bots);
    assert!(
        entry
            .errors
            .iter()
            .any(|e| e.message.contains("no-such-child")),
        "{:?}",
        entry.errors
    );
}

#[test]
fn listing_reads_the_base_from_the_cache_and_never_downloads() {
    let version = "7.0.8";
    install_full_base(version);
    let e = env(version);
    let ws = e.ws.path().to_str().unwrap();
    let (defs, _) = crate::workflow::list_defs(ws, ws).unwrap();
    let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
    assert!(names.contains(&"base-parent"), "{names:?}");

    // An uncached pin lists only the repo's own workflows, with no error and no network.
    set_pin(&e.ws, "7.0.99");
    write_repo_file(
        &e.ws,
        "workflows/mine.wf",
        &wf("mine", " script s { run = \"x\" }"),
    );
    let (defs, _) = crate::workflow::list_defs(ws, ws).unwrap();
    let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(names, ["mine"]);
}

/// An executable script in the temp workspace root (outside `.conductor/`).
fn write_tool(e: &Env, name: &str, body: &str) -> std::path::PathBuf {
    let path = e.ws.path().join(name);
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\n{body}\n{}",
            OK_SCRIPT.trim_start_matches("#!/bin/sh\n")
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// The shape of #3618: the repo has no pin, its implement step adds the first pin and deletes
/// the repo's `review-pr.wf`, and a later `call workflow` needs the base's copy.
#[test]
fn a_run_that_adds_the_first_pin_finds_a_deleted_override_in_the_base() {
    let version = "7.1.1";
    install_fixture_base(
        &base_cache_root(),
        version,
        &[
            (
                "workflows/review-pr.wf",
                &wf(
                    "review-pr",
                    " script rv { run = \".conductor/scripts/base-only.sh\" }",
                ),
            ),
            ("scripts/base-only.sh", OK_SCRIPT),
        ],
    );
    let e = env(version);
    std::fs::remove_file(e.ws.path().join(".conductor/pipeline.toml")).unwrap();
    write_repo_file(
        &e.ws,
        "workflows/iterate-pr.wf",
        &wf("iterate-pr", " call workflow review-pr"),
    );
    write_repo_file(
        &e.ws,
        "workflows/review-pr.wf",
        &wf(
            "review-pr",
            " script rv { run = \".conductor/scripts/repo-only.sh\" }",
        ),
    );
    write_repo_file(&e.ws, "scripts/repo-only.sh", OK_SCRIPT);

    let ws = e.ws.path().display().to_string();
    let implement = write_tool(
        &e,
        "implement.sh",
        &format!(
            "printf 'base = \"{version}\"\\n' > '{ws}/.conductor/pipeline.toml'\n\
             rm '{ws}/.conductor/workflows/review-pr.wf'"
        ),
    );
    let def = runkon_flow::dsl::parse_workflow_str(
        &wf(
            "ticket-to-pr",
            &format!(
                " script implement {{ run = \"{}\" }}\n \
                 script from-base {{ run = \".conductor/scripts/base-only.sh\" }}\n \
                 call workflow iterate-pr",
                implement.display()
            ),
        ),
        "<test>",
    )
    .unwrap();
    let result = crate::workflow::execute_workflow_standalone(&params(&e, def))
        .expect("the run finds review-pr in the base it adopted");
    assert!(result.all_succeeded);

    for name in ["ticket-to-pr", "iterate-pr", "review-pr"] {
        let rec = recorded(&e, name).unwrap_or_else(|| panic!("{name} recorded no base"));
        assert_eq!(rec.base_version, version, "{name}");
    }
}

#[test]
fn a_run_that_started_without_a_pin_and_never_gets_one_records_nothing() {
    let e = env("7.1.2");
    std::fs::remove_file(e.ws.path().join(".conductor/pipeline.toml")).unwrap();
    write_repo_file(&e.ws, "scripts/plain.sh", OK_SCRIPT);
    let def = runkon_flow::dsl::parse_workflow_str(
        &wf(
            "plain",
            " script s { run = \".conductor/scripts/plain.sh\" }",
        ),
        "<test>",
    )
    .unwrap();
    let result = crate::workflow::execute_workflow_standalone(&params(&e, def)).unwrap();
    assert!(result.all_succeeded);
    assert!(recorded(&e, "plain").is_none());
}

/// Two bases for the #3663 tests: in the older one `check.sh` fails, in the newer one it
/// succeeds when `CONDUCTOR_PIPELINE_BASE` names the newer base, and only the newer one has
/// `only-v2.wf`. Returns the newer base's SHA-256.
fn install_old_and_new_base(old: &str, new: &str) -> String {
    install_fixture_base(
        &base_cache_root(),
        old,
        &[(
            "scripts/check.sh",
            "#!/bin/sh\necho 'old base' >&2\nexit 1\n",
        )],
    );
    let check = format!(
        "#!/bin/sh\ncase \"$CONDUCTOR_PIPELINE_BASE\" in */{new}/*) ;; *) exit 1 ;; esac\n{}",
        OK_SCRIPT.trim_start_matches("#!/bin/sh\n")
    );
    install_fixture_base(
        &base_cache_root(),
        new,
        &[
            (
                "workflows/only-v2.wf",
                &wf(
                    "only-v2",
                    " script s { run = \".conductor/scripts/check.sh\" }",
                ),
            ),
            ("scripts/check.sh", &check),
        ],
    )
}

/// The shape of #3663: the run starts on one base, its implement step moves the worktree's
/// pin to a newer one, and the later steps (a base script, its `CONDUCTOR_PIPELINE_BASE` and
/// a child workflow) resolve from the newer base, which the run records.
#[test]
fn a_run_follows_a_newer_pin_its_worktree_sets() {
    let (v1, v2) = ("7.3.1", "7.3.2");
    let sha2 = install_old_and_new_base(v1, v2);
    let e = env(v1);
    let ws = e.ws.path().display().to_string();
    let implement = write_tool(
        &e,
        "implement.sh",
        &format!("printf 'base = \"{v2}\"\\n' > '{ws}/.conductor/pipeline.toml'"),
    );
    let def = runkon_flow::dsl::parse_workflow_str(
        &wf(
            "bump-pin",
            &format!(
                " script implement {{ run = \"{}\" }}\n \
                 script check {{ run = \".conductor/scripts/check.sh\" }}\n \
                 call workflow only-v2",
                implement.display()
            ),
        ),
        "<test>",
    )
    .unwrap();
    let result = crate::workflow::execute_workflow_standalone(&params(&e, def))
        .expect("the run follows the newer pin");
    assert!(result.all_succeeded);

    for name in ["bump-pin", "only-v2"] {
        let rec = recorded(&e, name).unwrap_or_else(|| panic!("{name} recorded no base"));
        assert_eq!(rec.base_version, v2, "{name}");
        assert_eq!(rec.base_sha256, sha2, "{name}");
    }
}

/// A pin lowered by the run's own worktree is ignored: the run keeps its base, finds the file
/// only that base has, and records nothing new.
#[test]
fn a_run_ignores_an_older_pin() {
    let (v1, v2) = ("7.3.3", "7.3.4");
    let sha2 = install_old_and_new_base(v1, v2);
    let e = env(v2);
    let ws = e.ws.path().display().to_string();
    let lower = write_tool(
        &e,
        "lower.sh",
        &format!("printf 'base = \"{v1}\"\\n' > '{ws}/.conductor/pipeline.toml'"),
    );
    let def = runkon_flow::dsl::parse_workflow_str(
        &wf(
            "lower-pin",
            &format!(
                " script lower {{ run = \"{}\" }}\n \
                 script check {{ run = \".conductor/scripts/check.sh\" }}\n \
                 call workflow only-v2",
                lower.display()
            ),
        ),
        "<test>",
    )
    .unwrap();
    let result = crate::workflow::execute_workflow_standalone(&params(&e, def))
        .expect("the run keeps its base");
    assert!(result.all_succeeded);
    let rec = recorded(&e, "lower-pin").unwrap();
    assert_eq!(rec.base_version, v2);
    assert_eq!(rec.base_sha256, sha2);
}

/// Only the worktree's own pin moves a run: a newer pin in the registered checkout (a pull on
/// main, another branch) leaves the run on its base, so a workflow only the newer base has
/// stays unfindable.
#[test]
fn a_run_ignores_a_newer_pin_in_the_registered_checkout() {
    let (v1, v2) = ("7.3.5", "7.3.6");
    install_old_and_new_base(v1, v2);
    let e = env(v1);
    let checkout = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(checkout.path().join(".conductor")).unwrap();
    set_pin(&checkout, v1);
    let bump = write_tool(
        &e,
        "bump-checkout.sh",
        &format!(
            "printf 'base = \"{v2}\"\\n' > '{}/.conductor/pipeline.toml'",
            checkout.path().display()
        ),
    );
    let def = runkon_flow::dsl::parse_workflow_str(
        &wf(
            "checkout-pin",
            &format!(
                " script bump {{ run = \"{}\" }}\n call workflow only-v2",
                bump.display()
            ),
        ),
        "<test>",
    )
    .unwrap();
    let mut p = params(&e, def);
    p.repo_path = checkout.path().display().to_string();
    let result = crate::workflow::execute_workflow_standalone(&p);
    let failed = result.map(|r| !r.all_succeeded).unwrap_or(true);
    assert!(failed, "the run must not follow a pin outside its worktree");
    let pin = std::fs::read_to_string(checkout.path().join(".conductor/pipeline.toml")).unwrap();
    assert!(
        pin.contains(v2),
        "the step really did move the checkout's pin: {pin}"
    );
    assert_eq!(recorded(&e, "checkout-pin").unwrap().base_version, v1);
}

/// #3646: `[models] implement = ...` in the repo's `pipeline.toml` changes the model the step
/// runs on while the brief still resolves from the base; the user's `config.toml` table beats
/// it, and a run-level model beats both.
#[test]
fn a_models_override_sets_the_model_while_the_brief_stays_the_bases() {
    let version = "7.2.1";
    install_fixture_base(
        &base_cache_root(),
        version,
        &[(
            "agents/implement.md",
            "---\nrole: actor\nmodel: base-model\n---\n\nbase brief\n",
        )],
    );
    let e = env(version);
    std::fs::write(
        e.ws.path().join(".conductor/pipeline.toml"),
        format!("base = \"{version}\"\n\n[models]\nimplement = \"override-model\"\n"),
    )
    .unwrap();
    let ws = e.ws.path().to_str().unwrap();

    // The brief is the base's, frontmatter model and all.
    let agent = crate::agent_config::load_agent(
        ws,
        ws,
        &crate::agent_config::AgentSpec::Name("implement".into()),
        None,
        &[],
    )
    .unwrap();
    assert!(agent.prompt.contains("base brief"), "{}", agent.prompt);
    assert_eq!(agent.model.as_deref(), Some("base-model"));

    let conn = std::sync::Arc::new(std::sync::Mutex::new(
        crate::db::open_database(&e.db_path).unwrap(),
    ));
    let ctx = crate::workflow::run_context::WorktreeRunContext::new(
        e.ws.path(),
        ws,
        None,
        None,
        Some("r1".into()),
        "run-1",
        "wf",
        None,
        None,
    );
    let step = |config: &Config, agent: &str, run_model: Option<&str>| {
        let adapter = crate::workflow::runkon_bridge::RkActionExecutorAdapter::new(
            config.clone(),
            conn.clone(),
            e.db_path.clone(),
            None,
        );
        let params = runkon_flow::traits::action_executor::ActionParams {
            name: agent.into(),
            inputs: Default::default(),
            retries_remaining: 0,
            retry_error: None,
            snippets: vec![],
            dry_run: false,
            gate_feedback: None,
            extensions: Default::default(),
            model: run_model.map(str::to_string),
            as_identity: None,
            plugin_dirs: vec![],
        };
        adapter.step_model(&ctx, &params)
    };
    let model =
        |config: &Config, run_model: Option<&str>| step(config, "implement", run_model).unwrap();
    let config = Config::default();

    // The override applies; other agents keep their brief's model.
    assert_eq!(model(&config, None).as_deref(), Some("override-model"));
    assert_eq!(step(&config, "plan", None).unwrap(), None);
    // A run-level model wins.
    assert_eq!(
        model(&config, Some("run-model")).as_deref(),
        Some("run-model")
    );

    // The user's [repos.<slug>.models] beats pipeline.toml (repo r1 is `test-repo`).
    let mut user = Config::default();
    user.repos.insert(
        "test-repo".into(),
        crate::config::RepoUserSettings {
            models: [("implement".to_string(), "user-model".to_string())].into(),
            ..Default::default()
        },
    );
    assert_eq!(model(&user, None).as_deref(), Some("user-model"));
    assert_eq!(
        model(&user, Some("run-model")).as_deref(),
        Some("run-model")
    );

    // Without the table, nothing changes: the brief's model decides.
    std::fs::write(
        e.ws.path().join(".conductor/pipeline.toml"),
        format!("base = \"{version}\"\n"),
    )
    .unwrap();
    assert_eq!(model(&config, None), None);

    // An invalid table fails the step, naming the file.
    std::fs::write(
        e.ws.path().join(".conductor/pipeline.toml"),
        format!("base = \"{version}\"\n[models]\nimplement = \"\"\n"),
    )
    .unwrap();
    let err = step(&config, "implement", None).unwrap_err().to_string();
    assert!(err.contains("pipeline.toml"), "{err}");
}

/// A script that notes `name` in the worktree's `ran.txt` and succeeds.
fn noting_script(name: &str) -> String {
    let rest = OK_SCRIPT.trim_start_matches("#!/bin/sh\n");
    format!("#!/bin/sh\necho {name} >> ran.txt\n{rest}")
}

/// #4162: with `[scripts] extensions = ["kts"]` a repo's `pr-body.kts` replaces the base's
/// `pr-body.sh`, both for a workflow's `run` and for a base script that finds it with the real
/// lib-path.sh's `lib_path`. Without the key the base's script runs in both.
#[test]
fn an_added_script_extension_overrides_a_base_script_only_with_the_key() {
    let version = "7.8.1";
    let caller = "#!/usr/bin/env bash\nset -euo pipefail\n\
        source \"$(dirname \"${BASH_SOURCE[0]}\")/lib-path.sh\"\n\
        lib_run \"$(lib_path pr-body)\"\n";
    install_fixture_base(
        &base_cache_root(),
        version,
        &[
            ("scripts/pr-body.sh", &noting_script("base")),
            ("scripts/caller.sh", caller),
            (
                "scripts/lib-path.sh",
                include_str!("../../../../.conductor/scripts/lib-path.sh"),
            ),
        ],
    );
    let run = |scripts_table: &str| {
        let e = env(version);
        let toml = format!("base = \"{version}\"\n{scripts_table}");
        write_repo_file(&e.ws, "pipeline.toml", &toml);
        write_repo_file(&e.ws, "scripts/pr-body.kts", &noting_script("kts"));
        let def = runkon_flow::dsl::parse_workflow_str(
            &wf(
                "exts",
                " script direct { run = \".conductor/scripts/pr-body\" }\n \
                 script sibling { run = \".conductor/scripts/caller\" }",
            ),
            "<test>",
        )
        .unwrap();
        let result = crate::workflow::execute_workflow_standalone(&params(&e, def)).unwrap();
        assert!(result.all_succeeded);
        let ran = std::fs::read_to_string(e.ws.path().join("ran.txt")).unwrap();
        (ran, recorded(&e, "exts").unwrap().overrides)
    };

    let (ran, overrides) = run("[scripts]\nextensions = [\"kts\"]\n");
    assert_eq!(ran, "kts\nkts\n");
    assert_eq!(overrides, ["scripts/pr-body.kts"]);

    let (ran, overrides) = run("");
    assert_eq!(ran, "base\nbase\n");
    assert!(overrides.is_empty(), "{overrides:?}");
}

/// The key also works in a repo that pins no base.
#[test]
fn an_added_script_extension_works_without_a_pinned_base() {
    let e = env("7.8.2");
    write_repo_file(
        &e.ws,
        "pipeline.toml",
        "[scripts]\nextensions = [\"kts\"]\n",
    );
    write_repo_file(&e.ws, "scripts/mine.kts", &noting_script("kts"));
    let def = runkon_flow::dsl::parse_workflow_str(
        &wf("own", " script s { run = \".conductor/scripts/mine\" }"),
        "<test>",
    )
    .unwrap();
    let result = crate::workflow::execute_workflow_standalone(&params(&e, def)).unwrap();
    assert!(result.all_succeeded);
    let ran = std::fs::read_to_string(e.ws.path().join("ran.txt")).unwrap();
    assert_eq!(ran, "kts\n");
    assert!(recorded(&e, "own").is_none());
}
