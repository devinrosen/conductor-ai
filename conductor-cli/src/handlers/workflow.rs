use anyhow::{Context, Result};
use rusqlite::Connection;

use conductor_core::config::Config;
use conductor_core::queue::step_pools::StepPools;
use conductor_core::queue::{
    answer_held_gate, resume_run, GateAnswer, GateHolder, ResumeOptions, RunPage,
};
use conductor_core::repo::RepoManager;
use conductor_core::tickets::TicketSyncer;
use conductor_core::waits::{ResourceWait, Wait};
use conductor_core::workflow::{is_workflow_call_step, ConductorWorkflowRun, WorkflowExecConfig};
use conductor_core::workflow_config;
use conductor_core::worktree::WorktreeManager;

/// Registered so stale-process checks cover foreground runs (the reaper runs here too).
fn register_foreground_run() -> Option<conductor_core::process_registry::ProcessGuard> {
    conductor_core::process_registry::register_or_warn(
        conductor_core::process_registry::ProcessKind::Workflow,
    )
}

/// Parse `--after`: RFC 3339, or epoch seconds.
fn parse_after(s: &str) -> Result<chrono::DateTime<chrono::Utc>> {
    if let Ok(secs) = s.trim().parse::<i64>() {
        return chrono::DateTime::from_timestamp(secs, 0)
            .with_context(|| format!("invalid epoch seconds: {s}"));
    }
    Ok(chrono::DateTime::parse_from_rfc3339(s.trim())
        .with_context(|| format!("--after must be RFC 3339 or epoch seconds, got '{s}'"))?
        .with_timezone(&chrono::Utc))
}

/// The CLI's `WorkflowResumeInput` for resuming `id` from the failed step with
/// no overrides; the Resume handler takes model, step and restart from what `resume_run` allowed.
fn cli_resume_input<'a>(
    config: &'a Config,
    id: &'a str,
    usage_admission: conductor_core::workflow::UsageAdmission,
) -> conductor_core::workflow::WorkflowResumeInput<'a> {
    conductor_core::workflow::WorkflowResumeInput {
        config,
        workflow_run_id: id,
        model: None,
        runtime: None,
        from_step: None,
        restart: false,
        conductor_bin_dir: conductor_core::workflow::resolve_conductor_bin_dir(),
        branch_build: None,
        event_sinks: vec![],
        db_path: None,
        shutdown: None,
        usage_admission,
    }
}

/// `conductor workflow resume <id> --after <ts>`: the detached usage-limit waiter (#3492).
fn run_usage_waiter(conn: &Connection, config: &Config, id: &str, after: &str) -> Result<()> {
    use conductor_core::usage::waiter::{run_waiter, SystemClock, WaiterOutcome};

    let after = parse_after(after)?;
    let _guard = conductor_core::process_registry::register_or_warn(
        conductor_core::process_registry::ProcessKind::Waiter,
    );
    println!(
        "Usage waiter for run {id}: resuming after {} (pid {})",
        after.to_rfc3339(),
        std::process::id()
    );
    let mut resume = || {
        let input = cli_resume_input(
            config,
            id,
            conductor_core::workflow::UsageAdmission::Check { force: false },
        );
        conductor_core::workflow::resume_workflow(&input)
    };
    let outcome = run_waiter(
        conn,
        config,
        id,
        after,
        std::process::id(),
        &SystemClock,
        &mut resume,
    );
    match outcome {
        Ok(WaiterOutcome::NotClaimed(why)) => println!("Not waiting: {why}."),
        Ok(WaiterOutcome::Abandoned(why)) => println!("Not resuming: {why}."),
        Ok(WaiterOutcome::GaveUp(why)) => {
            eprintln!("Gave up resuming run {id}: {why}");
            std::process::exit(1);
        }
        Ok(WaiterOutcome::Resumed(result)) if result.all_succeeded => {
            println!("Workflow resumed and completed successfully.")
        }
        Ok(WaiterOutcome::Resumed(result)) => {
            if let Some(wait) = conductor_core::workflow::result_wait(&result) {
                println!("Workflow resumed; it {wait}.");
                return Ok(());
            }
            eprintln!("Workflow resumed but finished with failures.");
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("Usage waiter for run {id} failed: {e}");
            std::process::exit(1);
        }
    }
    Ok(())
}

/// Where a standalone workflow run executes.
#[derive(Clone)]
struct ExecTarget {
    worktree_id: Option<String>,
    working_dir: String,
    repo_path: String,
    ticket_id: Option<String>,
    repo_id: Option<String>,
    target_label: Option<String>,
}

impl ExecTarget {
    fn for_worktree(
        wt: &conductor_core::worktree::Worktree,
        r: &conductor_core::repo::Repo,
    ) -> Self {
        Self {
            worktree_id: Some(wt.id.clone()),
            working_dir: wt.path.clone(),
            repo_path: r.local_path.clone(),
            ticket_id: wt.ticket_id.clone(),
            repo_id: Some(r.id.clone()),
            target_label: Some(format!("{}/{}", r.slug, wt.slug)),
        }
    }

    fn for_repo(r: &conductor_core::repo::Repo) -> Self {
        Self {
            worktree_id: None,
            working_dir: r.local_path.clone(),
            repo_path: r.local_path.clone(),
            ticket_id: None,
            repo_id: Some(r.id.clone()),
            target_label: Some(r.slug.clone()),
        }
    }

    /// A repo-level target: a registered repo with no worktree.
    fn is_repo_level(&self) -> bool {
        self.worktree_id.is_none() && self.repo_id.is_some()
    }
}

/// Resolve a directory to the registered worktree containing it, else the
/// registered repo whose checkout contains it. Returns the workflow lookup
/// paths `(wt_path, repo_path)` and the target. `None` when `dir` is in neither.
fn resolve_dir_target(
    conn: Option<&Connection>,
    config: &Config,
    dir: &std::path::Path,
) -> anyhow::Result<Option<(String, String, ExecTarget)>> {
    let Some(conn) = conn else {
        return Ok(None);
    };
    let repo_mgr = RepoManager::new(conn, config);
    if let Some(wt) = WorktreeManager::new(conn, config).find_by_cwd(dir)? {
        let r = repo_mgr.get_by_id(&wt.repo_id)?;
        let target = ExecTarget::for_worktree(&wt, &r);
        return Ok(Some((wt.path, r.local_path, target)));
    }
    Ok(repo_mgr.find_by_path(dir)?.map(|r| {
        let target = ExecTarget::for_repo(&r);
        (r.local_path.clone(), r.local_path, target)
    }))
}

/// The `(wt_path, repo_path)` script search dirs for `validate --templates`.
/// Inside a registered worktree the worktree is searched first and the main
/// checkout second; otherwise `dir` is used as-is. A failed lookup also falls
/// back to `dir`, with a warning, so the user knows why a variable may be
/// reported as unknown.
fn template_script_dirs(
    conn: Option<&Connection>,
    config: &Config,
    dir: String,
) -> (String, String) {
    let lookup = std::path::absolute(&dir)
        .map_err(anyhow::Error::from)
        .and_then(|abs| resolve_dir_target(conn, config, &abs))
        .map(|found| found.map(|(wt_path, repo_path, _)| (wt_path, repo_path)));
    pick_script_dirs(dir, lookup)
}

fn pick_script_dirs(
    dir: String,
    lookup: anyhow::Result<Option<(String, String)>>,
) -> (String, String) {
    match lookup {
        Ok(Some(dirs)) => dirs,
        Ok(None) => (dir.clone(), dir),
        Err(e) => {
            eprintln!(
                "warning: could not resolve {dir} as a registered worktree, using it as-is: {e}"
            );
            (dir.clone(), dir)
        }
    }
}

/// The per-run options that vary between standalone run call sites.
struct ExecOptions {
    model: Option<String>,
    exec_config: WorkflowExecConfig,
    inputs: std::collections::HashMap<String, String>,
    extra_plugin_dirs: Vec<String>,
    db_path: Option<std::path::PathBuf>,
    usage_admission: conductor_core::workflow::UsageAdmission,
}

/// Build a top-level (depth 0, no parent) `WorkflowExecStandalone`, filling
/// the defaults every call site shares.
fn exec_params(
    config: &Config,
    workflow: conductor_core::workflow::WorkflowDef,
    target: ExecTarget,
    opts: ExecOptions,
) -> conductor_core::workflow::WorkflowExecStandalone {
    conductor_core::workflow::WorkflowExecStandalone {
        usage_admission: opts.usage_admission,
        worktree_id: target.worktree_id,
        ticket_id: target.ticket_id,
        repo_id: target.repo_id,
        model: opts.model,
        inputs: opts.inputs,
        target_label: target.target_label,
        conductor_bin_dir: conductor_core::workflow::resolve_conductor_bin_dir(),
        extra_plugin_dirs: opts.extra_plugin_dirs,
        db_path: opts.db_path,
        ..conductor_core::workflow::WorkflowExecStandalone::new(
            config.clone(),
            workflow,
            target.working_dir,
            target.repo_path,
            opts.exec_config,
        )
    }
}

/// The admission mode for a launch spec: the decision the MCP server already
/// made, or `Skip`. The detached child never re-checks (the probe can take
/// longer than the parent waits for startup).
#[cfg(unix)]
fn spec_admission(
    decision: Option<conductor_core::usage::admission::AdmissionDecision>,
) -> conductor_core::workflow::UsageAdmission {
    decision
        .map(|d| conductor_core::workflow::UsageAdmission::Admitted(Box::new(d)))
        .unwrap_or_default()
}

/// Handle `workflow launch-detached`: read the [`LaunchSpec`] from stdin and
/// start it as the detached child. Only returns on a startup failure, which
/// `main` reports on the notify pipe.
#[cfg(unix)]
fn launch_detached(config: &Config, notify_fd: i32) -> Result<()> {
    use crate::background::LaunchSpec;
    use std::io::Read;

    let _process_guard = register_foreground_run();
    let mut payload = Vec::new();
    std::io::stdin()
        .read_to_end(&mut payload)
        .context("failed to read the launch spec from stdin")?;
    let spec: LaunchSpec =
        serde_json::from_slice(&payload).context("invalid launch spec on stdin")?;

    match spec {
        LaunchSpec::Run {
            workflow_name,
            worktree_id,
            working_dir,
            repo_path,
            ticket_id,
            repo_id,
            inputs,
            dry_run,
            target_label,
            db_path,
            usage_admission,
        } => {
            let workflow = conductor_core::workflow::load_def_for_run(
                &working_dir,
                &repo_path,
                &workflow_name,
            )?;
            let params = exec_params(
                config,
                workflow,
                ExecTarget {
                    worktree_id,
                    working_dir,
                    repo_path,
                    ticket_id,
                    repo_id,
                    target_label,
                },
                ExecOptions {
                    usage_admission: spec_admission(usage_admission),
                    model: None,
                    exec_config: WorkflowExecConfig {
                        dry_run,
                        ..WorkflowExecConfig::default()
                    },
                    inputs,
                    extra_plugin_dirs: vec![],
                    db_path: db_path.clone(),
                },
            );
            crate::background::run_as_background_child(params, db_path, notify_fd)
        }
        LaunchSpec::Resume {
            run_id,
            from_step,
            model,
            db_path,
            usage_admission,
            queue,
            branch_build,
        } => {
            let params = conductor_core::workflow::WorkflowResumeStandalone {
                usage_admission: spec_admission(usage_admission),
                config: config.clone(),
                workflow_run_id: run_id,
                model,
                runtime: None,
                from_step,
                restart: false,
                db_path: db_path.clone(),
                conductor_bin_dir: conductor_core::workflow::resolve_conductor_bin_dir(),
                branch_build,
                shutdown: None,
                event_sinks: vec![],
            };
            crate::background::resume_as_background_child(params, queue, db_path, notify_fd)
        }
        LaunchSpec::Start {
            run_id,
            start,
            db_path,
            branch_build,
        } => {
            let pending = conductor_core::workflow::PendingRunStart {
                config: config.clone(),
                run_id,
                start,
                db_path: db_path.clone(),
                conductor_bin_dir: conductor_core::workflow::resolve_conductor_bin_dir(),
                branch_build,
            };
            crate::background::start_as_background_child(pending, db_path, notify_fd)
        }
    }
}

use crate::commands::WorkflowCommands;
use crate::helpers::{report_workflow_result, truncate_str};

/// `workflow validate`. `conn` is `None` for a static validate with no usable
/// database (#3470); `--dry-run` always has one.
fn validate(command: WorkflowCommands, conn: Option<&Connection>, config: &Config) -> Result<()> {
    let WorkflowCommands::Validate {
        repo,
        worktree,
        name,
        all,
        path,
        templates,
        dry_run,
        inputs,
        json,
        base_dir: _,
    } = command
    else {
        unreachable!("validate is only called with WorkflowCommands::Validate");
    };
    // `--base-dir` was applied to the environment at startup (`apply_base_dir_flag`); say
    // which unreleased base is in use, on stderr when stdout carries JSON.
    if let Some(dir) = conductor_core::pipeline::base_dir_override() {
        let line = match conductor_core::pipeline::local_base(&dir) {
            Ok(b) => format!(
                "using unreleased pipeline base {} ({}) from {}",
                b.version,
                b.commit.chars().take(12).collect::<String>(),
                dir.display()
            ),
            Err(e) => anyhow::bail!("{e}"),
        };
        if json {
            eprintln!("{line}");
        } else {
            println!("{line}");
        }
    }
    if !all && name.is_none() && !templates {
        anyhow::bail!(
            "either <NAME>, --all or --templates must be provided. \
             Use --all to validate every workflow."
        );
    }
    // `--templates` alone checks only the embedded templates: no repo
    // or worktree to resolve.
    let templates_only = templates && !all && name.is_none();
    if dry_run && templates_only {
        anyhow::bail!(
            "--dry-run starts a workflow, and templates can't be started. \
             Pass <NAME> or --all."
        );
    }

    // Where a smoke run executes (only set when --dry-run resolves one).
    let mut smoke_target: Option<ExecTarget> = None;

    let (wt_path, repo_path) = if templates_only {
        let dir = path.clone().unwrap_or_else(|| ".".to_string());
        template_script_dirs(conn, config, dir)
    } else if let Some(ref dir) = path {
        let abs = std::path::absolute(dir)?;
        // A static validate must not fail on a database it only reads
        // optionally: warn and use the directory as-is.
        let found = match resolve_dir_target(conn, config, &abs) {
            Ok(found) => found,
            Err(e) if !dry_run => {
                eprintln!(
                    "warning: could not resolve {dir} as a registered worktree, \
                     using it as-is: {e}"
                );
                None
            }
            Err(e) => return Err(e),
        };
        if let Some((wt_path, repo_path, target)) = found {
            smoke_target = Some(target);
            (wt_path, repo_path)
        } else {
            // Unregistered directory: used as-is, no database ids.
            smoke_target = Some(ExecTarget {
                worktree_id: None,
                working_dir: dir.clone(),
                repo_path: dir.clone(),
                ticket_id: None,
                repo_id: None,
                target_label: Some(dir.clone()),
            });
            (dir.clone(), dir.clone())
        }
    } else if repo.is_some() && worktree.is_some() {
        let Some(conn) = conn else {
            anyhow::bail!(
                "looking up <repo> <worktree> needs the conductor database, which was not \
                 found or not readable at {}; pass --path <dir> instead.",
                conductor_core::config::db_path().display()
            );
        };
        let repo_mgr = RepoManager::new(conn, config);
        // SAFETY: guarded by `repo.is_some()` above
        let r = repo_mgr.get_by_slug(repo.as_deref().unwrap())?;
        let wt_mgr = WorktreeManager::new(conn, config);
        // SAFETY: guarded by `worktree.is_some()` above
        let wt = wt_mgr.get_by_slug_or_branch(&r.id, worktree.as_deref().unwrap())?;
        smoke_target = Some(ExecTarget::for_worktree(&wt, &r));
        (wt.path, r.local_path)
    } else if repo.is_some() || worktree.is_some() {
        anyhow::bail!(
            "--repo and --worktree must be supplied together; \
             got only {}. Pass both or omit both to auto-detect from CWD.",
            if repo.is_some() {
                "--repo"
            } else {
                "--worktree"
            }
        );
    } else {
        let cwd = std::env::current_dir()?;
        let (wt_path, repo_path, target) =
            resolve_dir_target(conn, config, &cwd)?.ok_or_else(|| {
                anyhow::anyhow!(
                    "Could not detect a registered repo or worktree from the current \
                     directory. Run from inside a registered repo's checkout or a \
                     conductor worktree, pass <repo> <worktree>, or pass --path <dir>.{}",
                    if conn.is_none() {
                        " (The conductor database was not available.)"
                    } else {
                        ""
                    }
                )
            })?;
        smoke_target = Some(target);
        (wt_path, repo_path)
    };

    // Fetch the repo's pinned pipeline base if it isn't cached, so the validation below and
    // the smoke runs resolve workflows, scripts, agents and schemas from it like a run does.
    conductor_core::pipeline::RunPipeline::resolve(
        std::path::Path::new(&wt_path),
        std::path::Path::new(&repo_path),
        conductor_core::pipeline::FetchPolicy::FetchIfMissing,
    )?;

    // Collect workflows to validate.
    let workflows: Vec<conductor_core::workflow::WorkflowDef>;
    let mut parse_errors: Vec<String> = Vec::new();
    let mut parse_error_pairs: Vec<(String, String)> = Vec::new();

    if templates_only {
        workflows = Vec::new();
    } else if all {
        let (defs, warnings) = conductor_core::workflow::list_defs(&wt_path, &repo_path)?;
        for w in &warnings {
            parse_errors.push(format!("{}: {}", w.file, w.message));
            parse_error_pairs.push((w.file.clone(), w.message.clone()));
        }
        workflows = defs;
        if workflows.is_empty() && parse_errors.is_empty() && !templates {
            if !json {
                println!("No workflow files found.");
            }
            return Ok(());
        }
    } else {
        // SAFETY: the `!all && name.is_none()` guard above ensures `name` is `Some` here.
        let wf_name = name
            .as_deref()
            .expect("name must be Some when --all is not set");
        match conductor_core::workflow::load_def_by_name(&wt_path, &repo_path, wf_name) {
            Ok(def) => workflows = vec![def],
            Err(e) if json => {
                // A named target that can't load is still one report.
                print_smoke_json(&SmokeReport::failed(wf_name, e.to_string()));
                std::process::exit(1);
            }
            Err(e) => return Err(e.into()),
        }
    };

    let known_bots: std::collections::HashSet<String> =
        config.github.apps.keys().cloned().collect();
    let wt_ref = wt_path.clone();
    let repo_ref = repo_path.clone();
    // TODO(#2349-followup): replace with DirectoryWorkflowResolver from runkon-flow once
    // conductor-core re-exports runkon_flow::dsl::WorkflowDef (currently the two types are
    // structurally identical but distinct Rust types — a From impl or re-export is required
    // before validate_workflows_batch can accept the runkon-flow resolver directly).
    // The error keeps "not found" apart from "broken", so an unfilled optional hook is
    // reported as info instead of an error (#3544).
    let loader =
        |name: &str| conductor_core::workflow::load_def_for_validation(&wt_ref, &repo_ref, name);
    let result = conductor_core::workflow::validate_workflows_batch(
        &workflows,
        &parse_errors,
        &wt_path,
        &repo_path,
        &known_bots,
        &loader,
    );

    let mut results = vec![result];
    if templates {
        results.push(conductor_core::workflow::validate_template_sources(
            &conductor_core::workflow_template::embedded_template_sources(),
            &wt_path,
            &repo_path,
        ));
    }

    let mut total = 0;
    let mut failed = 0;
    for result in &results {
        if json {
            total += result.total();
            failed += result.failed_count();
            continue;
        }
        // Report parse failures first.
        for err in &result.parse_errors {
            println!("FAIL  {err}");
        }

        // Report per-workflow results.
        for entry in &result.entries {
            if entry.errors.is_empty() {
                println!("PASS  {}", entry.name);
            } else {
                println!("FAIL  {}", entry.name);
                for e in &entry.errors {
                    println!("      \u{2717} {e}");
                }
            }
            for w in &entry.warnings {
                println!("      ~ warning: {}", w.message);
            }
            // Non-blocking notes, such as an optional hook no layer fills (#3544).
            for note in &entry.info {
                println!("      i info: {note}");
            }
        }
        total += result.total();
        failed += result.failed_count();
    }

    // Summary when validating multiple workflows.
    if (all || templates) && !json {
        println!("\n{}/{total} workflow(s) passed.", total - failed);
    }

    // `[models]` keys that name no agent the repo's workflows call (#3646). A warning, never
    // a failure.
    if !templates_only {
        print_model_override_warnings(conn, config, &wt_path, &repo_path, json);
        print_resource_warnings(&wt_path, &repo_path, json);
        print_old_setting_names(&wt_path, json);
        if !after_review_allowed(&wt_path, json) {
            failed += 1;
        }
    }

    // Smoke-start each workflow that passed the static checks.
    let mut smoke_failed = 0;
    if dry_run {
        let conn = conn.expect("--dry-run always opens the database");
        let mut base_inputs = std::collections::HashMap::new();
        for input_str in &inputs {
            match input_str.split_once('=') {
                Some((k, v)) => {
                    base_inputs.insert(k.to_string(), v.to_string());
                }
                None => {
                    anyhow::bail!("Invalid input format: '{input_str}'. Use key=value.")
                }
            }
        }
        let target = smoke_target
            .clone()
            .expect("--dry-run resolves a target unless templates-only");
        if json {
            for (file, message) in &parse_error_pairs {
                print_smoke_json(&SmokeReport::failed(file, message.clone()));
            }
        } else {
            println!();
        }
        for wf in &workflows {
            let static_failure = static_failure_entry(&results[0], wf);
            let mut report = if let Some(entry) = static_failure {
                // Failed the static checks: no smoke.
                if !json {
                    continue;
                }
                let mut report = SmokeReport::failed(
                    &wf.name,
                    entry
                        .errors
                        .iter()
                        .map(|e| e.to_string())
                        .collect::<Vec<_>>()
                        .join("; "),
                );
                report.warnings = entry.warnings.iter().map(|w| w.message.clone()).collect();
                report
            } else if target.is_repo_level() && !wf.targets.iter().any(|t| t == "repo") {
                let reason = format!(
                    "targets {:?}; a smoke run needs a worktree: pass <repo> <worktree>, \
                     or --path <worktree dir>",
                    wf.targets
                );
                let status = if all {
                    SmokeStatus::Skip
                } else {
                    SmokeStatus::Fail
                };
                let mut report = SmokeReport::new(&wf.name, status);
                report.human_lines = vec![format!(
                    "SMOKE {}  {}  {reason}",
                    if all { "SKIP" } else { "FAIL" },
                    wf.name
                )];
                report.error = Some(reason);
                report
            } else {
                smoke_one(
                    conn,
                    config,
                    wf,
                    &target,
                    &base_inputs,
                    /* skip_unfillable */ all,
                )
            };
            report.info = static_info(&results[0], wf);
            if report.status == SmokeStatus::Fail && static_failure.is_none() {
                smoke_failed += 1;
            }
            if json {
                print_smoke_json(&report);
            } else {
                for line in &report.human_lines {
                    println!("{line}");
                }
            }
        }
    }

    if failed > 0 || smoke_failed > 0 {
        std::process::exit(1);
    }
    Ok(())
}

/// `workflow active --json`: the active runs, each with its one wait in `wait` (`null` when it
/// waits on nothing) and its running and waiting steps in `active_steps`, each with its `pool`
/// (`null` when it is in none, #4189), and the runs that go on after a usage reset.
fn active_json(
    conn: &Connection,
    runs: &[ConductorWorkflowRun],
    pending: &[ConductorWorkflowRun],
) -> Result<serde_json::Value> {
    let ids: Vec<&str> = runs.iter().chain(pending).map(|r| r.id.as_str()).collect();
    let steps = conductor_core::workflow::get_active_steps_for_runs(conn, &ids)?;
    let pools = StepPools::now_if(conn, !steps.is_empty())?;
    let with_wait = |page: &RunPage, run: &ConductorWorkflowRun| -> Result<serde_json::Value> {
        let mut value = serde_json::to_value(run)?;
        value["wait"] = serde_json::to_value(page.wait(conn, run))?;
        let active = steps.get(&run.id).into_iter().flatten();
        let active = active.map(|step| step_with_pool(conn, &pools, step));
        value["active_steps"] = serde_json::Value::Array(active.collect::<Result<_>>()?);
        Ok(value)
    };
    let list = |runs: &[ConductorWorkflowRun]| -> Result<Vec<_>> {
        let page = RunPage::read(conn, runs, &[])?;
        runs.iter().map(|run| with_wait(&page, run)).collect()
    };
    Ok(serde_json::json!({
        "runs": list(runs)?,
        "pending_usage_resumes": list(pending)?,
    }))
}

/// `step` with the `pool` it is in, `null` when it is in none (#4189).
fn step_with_pool(
    conn: &Connection,
    pools: &StepPools,
    step: &conductor_core::workflow::WorkflowRunStep,
) -> Result<serde_json::Value> {
    let mut value = serde_json::to_value(step)?;
    let pool = pools.pool_of(conn, &step.workflow_run_id, &step.step_name)?;
    value["pool"] = serde_json::to_value(pool)?;
    Ok(value)
}

/// Whether `step` is running or waiting: a step that has a pool to report (#4189).
fn is_active_step(step: &conductor_core::workflow::WorkflowRunStep) -> bool {
    use conductor_core::workflow::WorkflowStepStatus;
    matches!(
        step.status,
        WorkflowStepStatus::Running | WorkflowStepStatus::Waiting
    )
}

/// `workflow run-show --json` (#4123): the run with all of its `steps`, the running and waiting
/// ones with their `pool`, as [`active_json`] has them.
fn run_show_json(conn: &Connection, run_id: &str) -> Result<serde_json::Value> {
    let run = conductor_core::workflow::get_workflow_run(conn, run_id)?
        .ok_or_else(|| anyhow::anyhow!("Workflow run not found: {run_id}"))?;
    let steps = conductor_core::workflow::get_workflow_steps(conn, &run.id)?;
    let pools = StepPools::now_if(conn, steps.iter().any(is_active_step))?;
    let steps = steps.iter().map(|step| -> Result<serde_json::Value> {
        if is_active_step(step) {
            step_with_pool(conn, &pools, step)
        } else {
            Ok(serde_json::to_value(step)?)
        }
    });
    let mut value = serde_json::to_value(&run)?;
    value["steps"] = serde_json::Value::Array(steps.collect::<Result<_>>()?);
    Ok(value)
}

/// `progress: <line>` for a running script step that reported progress (#4123).
fn step_progress_line(
    step: &conductor_core::workflow::WorkflowRunStep,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<String> {
    conductor_core::workflow::script_progress_line(step, now)
        .map(|line| format!("        progress: {line}"))
}

/// The line of a running script step that says it waits (#4616), such as `waits for you: Allow
/// access in the dialog on this Mac`.
fn step_wait_line(step: &conductor_core::workflow::WorkflowRunStep) -> Option<String> {
    conductor_core::workflow::step_script_wait_text(step).map(|text| format!("        {text}"))
}

/// The line `workflow active` adds for a run that waits for a place in a pool (#4094).
fn place_wait_line(wait: Option<&Wait>) -> Option<String> {
    match wait {
        Some(Wait::Resource(wait @ ResourceWait::Slot { .. })) => Some(wait.describe()),
        _ => None,
    }
}

/// Print the warnings of [`conductor_core::pipeline::model_override_warnings`] for the repo
/// at `repo_path`: to stdout under a `[models]` line, or to stderr with `--json` (stdout holds
/// one JSON report per line there). The user's `[repos.<slug>.models]` table is checked when
/// the database finds the repo.
fn print_model_override_warnings(
    conn: Option<&Connection>,
    config: &Config,
    wt_path: &str,
    repo_path: &str,
    json: bool,
) {
    let warnings =
        match conductor_core::pipeline::model_override_warnings(conn, config, wt_path, repo_path) {
            Ok(w) => w,
            Err(e) => vec![format!("could not check the [models] overrides: {e}")],
        };
    print_table_warnings("[models]", &warnings, json);
}

/// Print the warnings of [`conductor_core::pipeline::resource_warnings`] (#4094), as
/// [`print_model_override_warnings`] does.
fn print_resource_warnings(wt_path: &str, repo_path: &str, json: bool) {
    let warnings = match conductor_core::pipeline::resource_warnings(wt_path, repo_path) {
        Ok(w) => w,
        Err(e) => vec![format!("could not check the [step_pools] names: {e}")],
    };
    print_table_warnings("[step_pools]", &warnings, json);
}

/// List the old setting names (#4605) the checkout's `pipeline.toml` and `verify.toml` use, each
/// with its new name: under an `Old setting names` line, or to stderr with `--json`. An old name
/// still works, so this is information, never a failure.
fn print_old_setting_names(wt_path: &str, json: bool) {
    let old = conductor_core::pipeline::old_names_in(std::path::Path::new(wt_path));
    if old.is_empty() {
        return;
    }
    let lines = old
        .iter()
        .map(|o| format!("{}: {} is the old name of {}", o.file, o.old, o.new));
    if json {
        for line in lines {
            eprintln!("info: {line}");
        }
    } else {
        println!("\nOld setting names (they still work)");
        for line in lines {
            println!("      i info: {line}");
        }
    }
}

/// Whether `checks_after_review` in the checkout's verify.toml is one its CI allows (#4367); prints the
/// error otherwise, to stderr with `--json`. A verify.toml that can't be read is only a warning
/// here: `pipeline verify-config` and every script that reads the file refuse it.
fn after_review_allowed(wt_path: &str, json: bool) -> bool {
    use conductor_core::pipeline;
    let root = std::path::Path::new(wt_path);
    let path = root.join(pipeline::VERIFY_CONFIG_PATH);
    let config = match pipeline::load_verify_config(&path, pipeline::VERIFY_CONFIG_PATH) {
        Ok(config) => config,
        Err(e) => {
            print_table_warnings("verify.toml", &[e.to_string()], json);
            return true;
        }
    };
    let Some(problem) = pipeline::after_review_problem(root, &config) else {
        return true;
    };
    if json {
        eprintln!("error: {problem}");
    } else {
        println!("\nFAIL  {problem}");
    }
    false
}

/// Print `warnings` about the `pipeline.toml` table `heading`: under its name, or to stderr with
/// `--json`.
fn print_table_warnings(heading: &str, warnings: &[String], json: bool) {
    if warnings.is_empty() {
        return;
    }
    if json {
        for w in warnings {
            eprintln!("warning: {w}");
        }
    } else {
        println!("\n{heading}");
        for w in warnings {
            println!("      ~ warning: {w}");
        }
    }
}

/// Static `workflow validate` (no `--dry-run`), dispatched from `main()` before
/// `Conductor::open()` so a branch build never migrates the real database or
/// runs workflow maintenance (#3470). The database is opened read-only, only
/// when it exists and its schema isn't newer than this binary's.
/// Apply `workflow validate --base-dir <DIR>`: canonicalize the directory and export it as
/// `CONDUCTOR_PIPELINE_BASE_DIR`, so this process's base resolution, its smoke runs and every
/// subprocess and script step use the unreleased base. Called from `main` right after
/// parsing, before any thread starts. A no-op for every other command.
pub fn apply_base_dir_flag(command: &crate::commands::Commands) -> Result<()> {
    let crate::commands::Commands::Workflow {
        command:
            WorkflowCommands::Validate {
                base_dir: Some(dir),
                ..
            },
    } = command
    else {
        return Ok(());
    };
    let canonical = std::fs::canonicalize(dir)
        .with_context(|| format!("--base-dir {}: no such directory", dir.display()))?;
    // Fails early with a clear message when it isn't an unpacked base.
    conductor_core::pipeline::local_base(&canonical)?;
    std::env::set_var(conductor_core::pipeline::BASE_DIR_ENV, &canonical);
    Ok(())
}

/// Open the conductor database read-only for a static command, or warn on stderr and go
/// without it.
fn open_read_only_or_warn(db_path: &std::path::Path) -> Option<Connection> {
    match conductor_core::db::open_database_read_only(db_path) {
        Ok(conn) => conn,
        Err(e) => {
            eprintln!(
                "warning: not using the conductor database at {}: {e}",
                db_path.display()
            );
            None
        }
    }
}

pub fn handle_static_validate(command: WorkflowCommands) -> Result<()> {
    let config = conductor_core::config::load_config()?;
    let db_path = conductor_core::config::db_path();
    let conn = open_read_only_or_warn(&db_path);
    crate::helpers::check_prerequisites();
    validate(command, conn.as_ref(), &config)
}

/// `workflow diagram`, dispatched from `main()` before `Conductor::open()` like a static
/// `workflow validate`: it only reads, so a branch build never migrates the real database.
/// The database is opened read-only, only when it exists and its schema isn't newer than
/// this binary's.
pub fn handle_static_diagram(command: WorkflowCommands) -> Result<()> {
    let config = conductor_core::config::load_config()?;
    let db_path = conductor_core::config::db_path();
    let conn = open_read_only_or_warn(&db_path);
    diagram(command, conn.as_ref(), &config)
}

/// The `(wt_path, repo_path)` a diagram resolves workflows against: `<repo> [<worktree>]`
/// (a repo alone is its main checkout), else the registered worktree or repo containing the
/// current directory. A diagram of a file (`from_file`) falls back to the current directory
/// as-is when it is in neither, or when there is no database.
fn diagram_dirs(
    conn: Option<&Connection>,
    config: &Config,
    repo: Option<&str>,
    worktree: Option<&str>,
    from_file: bool,
) -> Result<(String, String)> {
    if let Some(repo) = repo {
        let Some(conn) = conn else {
            anyhow::bail!(
                "looking up <repo> needs the conductor database, which was not found or not \
                 readable at {}",
                conductor_core::config::db_path().display()
            );
        };
        let r = RepoManager::new(conn, config).get_by_slug(repo)?;
        return match worktree {
            Some(worktree) => {
                let wt =
                    WorktreeManager::new(conn, config).get_by_slug_or_branch(&r.id, worktree)?;
                Ok((wt.path, r.local_path))
            }
            None => Ok((r.local_path.clone(), r.local_path)),
        };
    }
    let cwd = std::env::current_dir()?;
    let found = match resolve_dir_target(conn, config, &cwd) {
        Ok(found) => found,
        Err(e) if from_file => {
            eprintln!(
                "warning: could not resolve {} as a registered worktree, using it as-is: {e}",
                cwd.display()
            );
            None
        }
        Err(e) => return Err(e),
    };
    match found {
        Some((wt_path, repo_path, _)) => Ok((wt_path, repo_path)),
        None if from_file => {
            let dir = cwd.to_string_lossy().into_owned();
            Ok((dir.clone(), dir))
        }
        None => anyhow::bail!(
            "Could not detect a registered repo or worktree from the current directory. Run \
             from inside a registered repo's checkout or a conductor worktree, pass <repo> \
             [<worktree>], or draw a file with --file.{}",
            if conn.is_none() {
                " (The conductor database was not available.)"
            } else {
                ""
            }
        ),
    }
}

fn diagram(command: WorkflowCommands, conn: Option<&Connection>, config: &Config) -> Result<()> {
    let WorkflowCommands::Diagram {
        name,
        repo,
        worktree,
        depth,
        collapse_do,
        focus,
        format,
        file,
        template_file,
        no_validate,
    } = command
    else {
        unreachable!("diagram is only called with WorkflowCommands::Diagram");
    };
    use conductor_core::workflow::{DiagramFormat, DiagramOptions, DiagramSource};

    let source = match (name, file, template_file) {
        (_, Some(path), _) => DiagramSource::File(path),
        (_, _, Some(path)) => DiagramSource::TemplateFile(path),
        (Some(name), None, None) => DiagramSource::Name(name),
        (None, None, None) => {
            anyhow::bail!("pass a workflow <NAME>, --file <PATH> or --template-file <PATH>")
        }
    };
    let from_file = !matches!(source, DiagramSource::Name(_));
    let (wt_path, repo_path) = diagram_dirs(
        conn,
        config,
        repo.as_deref(),
        worktree.as_deref(),
        from_file,
    )?;

    let options = DiagramOptions {
        depth,
        collapse_do,
        focus,
        format: match format {
            crate::commands::DiagramFormatArg::Mermaid => DiagramFormat::Mermaid,
            crate::commands::DiagramFormatArg::Json => DiagramFormat::Json,
        },
        validate: !no_validate,
    };
    let text = conductor_core::workflow::draw_diagram_for_config(
        &source, &wt_path, &repo_path, &options, config,
    )?;
    print!("{text}");
    Ok(())
}

pub fn handle_workflow(
    command: WorkflowCommands,
    conn: &Connection,
    config: &Config,
) -> Result<()> {
    // Finalize stuck workflow runs before handling any workflow command.
    conductor_core::workflow::run_workflow_maintenance(conn);

    match command {
        WorkflowCommands::Active { json } => {
            let runs = conductor_core::workflow::list_active_workflow_runs(conn, &[])?;
            let pending = conductor_core::workflow::list_pending_usage_resumes(conn)?;

            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&active_json(conn, &runs, &pending)?)?
                );
            } else if runs.is_empty() && pending.is_empty() {
                println!("No active workflow runs.");
            } else {
                let page = RunPage::read(conn, &runs, &[])?;
                for run in &runs {
                    let label = run.target_label.as_deref().unwrap_or("-");
                    let since = &run.started_at[..16.min(run.started_at.len())];
                    println!(
                        "  {:<26}  {:<30}  {:<10}  {label} ({since})",
                        &run.id[..26.min(run.id.len())],
                        run.workflow_name,
                        run.status,
                    );
                    if let Some(line) = place_wait_line(page.wait(conn, run).as_ref()) {
                        println!("    {line}");
                    }
                }
                if !pending.is_empty() {
                    println!("Waiting for a usage reset:");
                    let now = chrono::Utc::now();
                    for run in &pending {
                        let label = run.target_label.as_deref().unwrap_or("-");
                        println!(
                            "  {:<26}  {:<30}  {label}",
                            &run.id[..26.min(run.id.len())],
                            run.workflow_name,
                        );
                        if let Some(line) =
                            conductor_core::usage::limit::render_usage_limit(run, now)
                        {
                            println!("    {line}");
                        }
                    }
                }
            }
        }
        WorkflowCommands::Runs {
            repo,
            worktree,
            exclude_dismissed,
        } => {
            let repo_mgr = RepoManager::new(conn, config);
            let r = repo_mgr.get_by_slug(&repo)?;

            let agent_mgr = conductor_core::agent::AgentManager::new(conn);
            // The list shows each workflow's driver agent run; core drops the drivers of
            // dismissed workflow runs when asked.
            let runs = if let Some(wt_slug) = worktree {
                let wt_mgr = WorktreeManager::new(conn, config);
                let wt = wt_mgr.get_by_slug_or_branch(&r.id, &wt_slug)?;
                agent_mgr.list_for_worktree_filtered(&wt.id, exclude_dismissed)?
            } else {
                agent_mgr.list_for_repo_filtered(&r.id, exclude_dismissed)?
            };

            if runs.is_empty() {
                println!("No workflow runs found.");
            } else {
                println!(
                    "  {:<10}  {:<40}  {:<20}  STARTED AT",
                    "RUN ID", "WORKFLOW", "STATUS"
                );
                for run in &runs {
                    println!(
                        "  {:<10}  {:<40}  {:<20}  {}",
                        &run.id[..8.min(run.id.len())],
                        truncate_str(&run.prompt, 40),
                        run.status,
                        &run.started_at[..16.min(run.started_at.len())],
                    );
                }
            }
        }
        WorkflowCommands::List {
            repo,
            worktree,
            path,
        } => {
            let (wt_path, repo_path) = if let Some(ref dir) = path {
                (dir.clone(), dir.clone())
            } else {
                let repo_mgr = RepoManager::new(conn, config);
                let repo_slug = repo
                    .as_deref()
                    .context("--repo is required when --path is not used")?;
                let r = repo_mgr.get_by_slug(repo_slug)?;
                let wt_mgr = WorktreeManager::new(conn, config);
                let wt_slug = worktree
                    .as_deref()
                    .context("--worktree is required when --path is not used")?;
                let wt = wt_mgr.get_by_slug_or_branch(&r.id, wt_slug)?;
                (wt.path, r.local_path)
            };

            // Try new .wf files first, fall back to legacy .md
            let (wf_defs, wf_warnings) = conductor_core::workflow::list_defs(&wt_path, &repo_path)?;
            for w in &wf_warnings {
                eprintln!("warning: Failed to parse {}: {}", w.file, w.message);
            }
            if !wf_defs.is_empty() {
                for def in &wf_defs {
                    let node_count = def.total_nodes();
                    let display = if def.title.is_some() {
                        format!("{} [id: {}]", def.display_name(), def.name)
                    } else {
                        def.name.clone()
                    };
                    println!(
                        "  {:<40} {:<40} [{}, {} nodes]",
                        display, def.description, def.trigger, node_count
                    );
                }
            } else {
                let defs = workflow_config::load_workflow_defs(&wt_path, &repo_path)?;
                if defs.is_empty() {
                    println!(
                        "No workflows found. Create .conductor/workflows/<name>.wf in your repo."
                    );
                } else {
                    for def in &defs {
                        println!(
                            "  {:<20} {:<40} [{}, {} steps]",
                            def.name,
                            def.description,
                            def.trigger,
                            def.steps.len()
                        );
                    }
                }
            }
        }
        WorkflowCommands::Run {
            repo,
            worktree,
            name,
            pr,
            repo_flag,
            workflow_run,
            ticket,
            model,
            dry_run,
            no_fail_fast,
            step_timeout_secs,
            inputs,
            background,
            wait,
            timeout,
            stall_after,
            through_gates,
            json,
            background_notify_fd,
            plugin_dirs,
            force,
            usage_admission: usage_admission_json,
        } => {
            let mode = if let Some(fd) = background_notify_fd {
                LaunchMode::Child(fd)
            } else if wait {
                LaunchMode::Wait(WaitArgs {
                    timeout,
                    stall_after,
                    through_gates,
                    json,
                })
            } else if background {
                LaunchMode::Background
            } else {
                LaunchMode::Foreground
            };
            // A `--background` / `--wait` parent only starts the run (and waits on
            // it); the process that executes it registers itself.
            let _process_guard = match mode {
                LaunchMode::Foreground | LaunchMode::Child(_) => register_foreground_run(),
                LaunchMode::Background | LaunchMode::Wait(_) => None,
            };
            // `--background` parents check before detaching and pass the decision on.
            let admission = match usage_admission_json {
                Some(json) => conductor_core::workflow::UsageAdmission::Admitted(Box::new(
                    serde_json::from_str(&json).context("invalid --usage-admission")?,
                )),
                None => conductor_core::workflow::UsageAdmission::Check { force },
            };
            // Parse input key=value pairs (shared by both paths)
            let mut input_map = std::collections::HashMap::new();
            for input_str in &inputs {
                if let Some((key, value)) = input_str.split_once('=') {
                    input_map.insert(key.to_string(), value.to_string());
                } else {
                    anyhow::bail!("Invalid input format: '{}'. Use key=value.", input_str);
                }
            }

            let exec_config = WorkflowExecConfig {
                step_timeout: std::time::Duration::from_secs(step_timeout_secs),
                fail_fast: !no_fail_fast,
                dry_run,
                ..Default::default()
            };

            if dry_run {
                // With --background or --wait, stdout's first line is the run ID.
                let banner = "DRY RUN: Actor steps will show intended changes without committing.";
                if matches!(mode, LaunchMode::Foreground) {
                    println!("{banner}");
                } else {
                    eprintln!("{banner}");
                }
            }

            let opts = ExecOptions {
                usage_admission: admission.clone(),
                model: model.clone(),
                exec_config: exec_config.clone(),
                inputs: std::collections::HashMap::new(),
                extra_plugin_dirs: plugin_dirs,
                db_path: None,
            };

            if let (Some(pr_url), None) = (pr.as_deref(), repo.as_deref()) {
                // Ephemeral PR run: a temporary checkout tied to this process.
                if !matches!(mode, LaunchMode::Foreground) {
                    anyhow::bail!(
                        "--background and --wait need a registered target; pass the repo \
                         first: `conductor workflow run {name} <repo> --pr <number>`"
                    );
                }
                if pr_url.trim().parse::<u64>().is_ok() {
                    anyhow::bail!(
                        "A bare PR number needs the registered repo first: \
                         `conductor workflow run {name} <repo> --pr {pr_url}` \
                         (or pass the PR URL or owner/repo#N)"
                    );
                }
                let pr_ref = conductor_core::workflow_ephemeral::parse_pr_ref(pr_url)?;

                println!(
                    "Running workflow '{}' against PR #{} ({})...",
                    name,
                    pr_ref.number,
                    pr_ref.repo_slug()
                );
                if !dry_run {
                    let github = pr_ref.repo_slug();
                    let repo_id = RepoManager::new(conn, config)
                        .find_by_github(&github)?
                        .map(|repo| repo.id);
                    say_when_pool_is_full(conn, config, &name, repo_id.as_deref());
                }

                match conductor_core::workflow_ephemeral::run_workflow_on_pr(
                    config,
                    &pr_ref,
                    &name,
                    model.as_deref(),
                    None,
                    exec_config,
                    input_map,
                    dry_run,
                    conductor_core::workflow::resolve_conductor_bin_dir(),
                    admission.clone(),
                ) {
                    Ok(result) => report_workflow_result(result),
                    Err(e) => {
                        eprintln!("Workflow execution failed: {e}");
                        std::process::exit(1);
                    }
                }
            } else if let Some(ticket_spec) = ticket {
                // Checked before `--repo`, which here names the ticket's repo.
                let (ticket, repo_slug) = crate::helpers::resolve_ticket_arg(
                    conn,
                    config,
                    &ticket_spec,
                    repo_flag.as_deref(),
                    "using",
                )?;
                let repo_mgr = RepoManager::new(conn, config);
                let repo = repo_mgr.get_by_id(&ticket.repo_id)?;

                let workflow = conductor_core::workflow::load_def_for_run(
                    &repo.local_path,
                    &repo.local_path,
                    &name,
                )?;

                conductor_core::workflow::fill_ticket_id_input(
                    &workflow,
                    &mut input_map,
                    Some(&ticket.id),
                );
                conductor_core::workflow::apply_workflow_input_defaults(&workflow, &mut input_map)?;

                let header = format!(
                    "Running workflow '{}' ({} nodes) on ticket {}#{}...",
                    workflow.name,
                    workflow.total_nodes(),
                    repo_slug,
                    ticket.source_id
                );
                launch_run(
                    conn,
                    config,
                    &mode,
                    workflow,
                    ExecTarget {
                        ticket_id: Some(ticket.id.clone()),
                        ..ExecTarget::for_repo(&repo)
                    },
                    ExecOptions {
                        inputs: input_map,
                        ..opts
                    },
                    &header,
                )?;
            } else if let Some(repo_slug) = repo_flag {
                // Repo-targeted workflow run (no worktree)
                let repo_mgr = RepoManager::new(conn, config);
                let r = repo_mgr.get_by_slug(&repo_slug)?;

                let workflow = conductor_core::workflow::load_def_for_run(
                    &r.local_path,
                    &r.local_path,
                    &name,
                )?;

                if !workflow.targets.contains(&"repo".to_string()) {
                    eprintln!(
                        "Warning: workflow '{}' targets {:?}, not 'repo'. Proceeding anyway.",
                        name, workflow.targets
                    );
                }

                conductor_core::workflow::apply_workflow_input_defaults(&workflow, &mut input_map)?;

                let header = format!(
                    "Running workflow '{}' ({} nodes) on repo '{}'...",
                    workflow.name,
                    workflow.total_nodes(),
                    repo_slug
                );
                launch_run(
                    conn,
                    config,
                    &mode,
                    workflow,
                    ExecTarget::for_repo(&r),
                    ExecOptions {
                        inputs: input_map,
                        ..opts
                    },
                    &header,
                )?;
            } else if let Some(run_id) = workflow_run {
                // Workflow-run targeted run (e.g. postmortem workflows)
                let ctx = conductor_core::workflow::resolve_run_context(conn, &run_id, config)?;

                // Auto-inject the workflow_run_id input (user --input flags merge after)
                input_map
                    .entry("workflow_run_id".to_string())
                    .or_insert_with(|| run_id.clone());

                let workflow = conductor_core::workflow::load_def_for_run(
                    &ctx.working_dir,
                    &ctx.repo_path,
                    &name,
                )?;

                // The run targets the prior run's worktree, so its linked ticket
                // fills `ticket_id` here too (#3971).
                if let Some(ref wt_id) = ctx.worktree_id {
                    let wt = WorktreeManager::new(conn, config).get_by_id(wt_id)?;
                    conductor_core::workflow::fill_ticket_id_input(
                        &workflow,
                        &mut input_map,
                        wt.ticket_id.as_deref(),
                    );
                }
                conductor_core::workflow::apply_workflow_input_defaults(&workflow, &mut input_map)?;

                let header = format!(
                    "Running workflow '{}' ({} nodes) on workflow run {}...",
                    workflow.name,
                    workflow.total_nodes(),
                    run_id
                );
                launch_run(
                    conn,
                    config,
                    &mode,
                    workflow,
                    ExecTarget {
                        worktree_id: ctx.worktree_id.clone(),
                        working_dir: ctx.working_dir.clone(),
                        repo_path: ctx.repo_path.clone(),
                        ticket_id: None,
                        repo_id: ctx.repo_id.clone(),
                        target_label: Some(run_id.clone()),
                    },
                    ExecOptions {
                        inputs: input_map,
                        ..opts
                    },
                    &header,
                )?;
            } else {
                // Registered repo plus a worktree, or plus a PR whose linked worktree
                // the run targets (as MCP's `conductor_run_workflow` resolves it).
                // With neither positional (and, here, no --pr: it took the ephemeral
                // branch alone), the worktree holding the current directory is the target.
                let (r, cwd_wt) = match repo {
                    Some(slug) => (RepoManager::new(conn, config).get_by_slug(&slug)?, None),
                    None => match crate::helpers::worktree_for_cwd(conn, config)? {
                        Some((r, wt)) => {
                            // stderr, so --wait/--background keep the run ID first on stdout.
                            // The background child re-parses the same argv; its parent said it.
                            if !matches!(mode, LaunchMode::Child(_)) {
                                eprintln!(
                                    "Using worktree {}/{} (from the current directory)",
                                    r.slug, wt.slug
                                );
                            }
                            (r, Some(wt))
                        }
                        None => anyhow::bail!(
                            "a repo and worktree are required unless --pr, --repo, \
                             --workflow-run or --ticket is used; or run from inside a \
                             conductor worktree to use it"
                        ),
                    },
                };
                let repo_slug = r.slug.clone();
                let (wt, wt_label) = if let Some(wt) = cwd_wt {
                    let label = format!("{repo_slug}/{}", wt.slug);
                    (wt, label)
                } else if let Some(pr_arg) = pr {
                    let pr_number =
                        crate::helpers::parse_pr_arg(&pr_arg).map_err(|e| anyhow::anyhow!(e))?;
                    let wt = crate::helpers::resolve_pr_worktree(
                        conn,
                        config,
                        &r,
                        pr_number,
                        "`conductor worktree create`",
                    )?;
                    (wt, format!("{repo_slug}#{pr_number}"))
                } else {
                    let worktree_slug = worktree.ok_or_else(|| {
                        anyhow::anyhow!("a worktree (or --pr) is required with a repo")
                    })?;
                    let wt = WorktreeManager::new(conn, config)
                        .get_by_slug_or_branch(&r.id, &worktree_slug)?;
                    let label = format!("{repo_slug}/{}", wt.slug);
                    (wt, label)
                };

                let workflow =
                    conductor_core::workflow::load_def_for_run(&wt.path, &r.local_path, &name)?;

                // Fill ticket_id from the worktree's linked ticket (#3971), then
                // validate required inputs and apply defaults.
                conductor_core::workflow::fill_ticket_id_input(
                    &workflow,
                    &mut input_map,
                    wt.ticket_id.as_deref(),
                );
                conductor_core::workflow::apply_workflow_input_defaults(&workflow, &mut input_map)?;

                let header = format!(
                    "Running workflow '{}' ({} nodes) on {}...",
                    workflow.name,
                    workflow.total_nodes(),
                    wt_label
                );
                launch_run(
                    conn,
                    config,
                    &mode,
                    workflow,
                    ExecTarget {
                        target_label: Some(wt_label),
                        ..ExecTarget::for_worktree(&wt, &r)
                    },
                    ExecOptions {
                        inputs: input_map,
                        ..opts
                    },
                    &header,
                )?;
            }
        }
        WorkflowCommands::Wait {
            id,
            timeout,
            stall_after,
            through_gates,
            json,
        } => {
            wait_and_report(
                conn,
                &id,
                WaitArgs {
                    timeout,
                    stall_after,
                    through_gates,
                    json,
                },
            )?;
        }
        WorkflowCommands::RunStats {
            run_ids,
            compare,
            json,
        } => {
            let text = conductor_core::workflow::run_stats::render_run_stats(
                conn, &run_ids, &compare, json,
            )?;
            if json {
                println!("{text}");
            } else {
                print!("{text}");
            }
        }
        WorkflowCommands::ReviewShow {
            run_id,
            repo,
            pr,
            json,
        } => {
            use conductor_core::workflow::review_report::{
                find_review_run_by_slug, format_review_report, load_review_report,
            };
            let id = find_review_run_by_slug(conn, config, run_id.as_deref(), repo.as_deref(), pr)?;
            let report = load_review_report(conn, &id)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", format_review_report(&report));
            }
        }
        WorkflowCommands::StepLog {
            run_id,
            step_name,
            mode,
            lines,
        } => {
            use conductor_core::workflow::{
                get_step_by_id, render_step_log, resolve_step_log_target, StepLogMode,
            };
            let mode = StepLogMode::parse(Some(&mode), lines)?;
            let target = resolve_step_log_target(conn, &run_id, &step_name, mode)?;
            let log = render_step_log(&target, mode, |id| get_step_by_id(conn, id))?;
            print!("{log}");
        }
        WorkflowCommands::RunShow { id, json: true } => {
            let run = run_show_json(conn, &id)?;
            println!("{}", serde_json::to_string_pretty(&run)?);
        }
        WorkflowCommands::RunShow { id, json: false } => {
            match conductor_core::workflow::get_workflow_run(conn, &id)? {
                Some(run) => {
                    println!("Workflow Run: {}", run.id);
                    println!("  Name:    {}", run.workflow_name);
                    println!("  Status:  {}", run.status);
                    if let Some(ref refusal) = run.refused {
                        println!("  Stopped: refused: {}", refusal.reason);
                    } else if let Some(ref reason) = run.stop_reason {
                        println!("  Stopped: {reason}");
                    }
                    println!("  Trigger: {}", run.trigger);
                    println!("  Dry run: {}", run.dry_run);
                    println!("  Started: {}", run.started_at);
                    if let Some(ref ended) = run.ended_at {
                        println!("  Ended:   {ended}");
                    }
                    if !run.inputs.is_empty() {
                        println!("  Inputs:");
                        let mut sorted_inputs: Vec<_> = run.inputs.iter().collect();
                        sorted_inputs.sort_by_key(|(k, _)| k.as_str());
                        for (k, v) in sorted_inputs {
                            println!("    {k}: {v}");
                        }
                    }
                    if let Some(ref snapshot) = run.definition_snapshot {
                        println!("  Definition snapshot:");
                        for line in snapshot.lines() {
                            println!("    {line}");
                        }
                    }
                    if let Some(p) =
                        conductor_core::workflow::get_workflow_run_pipeline(conn, &run.id)?
                    {
                        println!(
                            "  Pipeline base: {} ({} repo override{})",
                            p.base_version,
                            p.overrides.len(),
                            if p.overrides.len() == 1 { "" } else { "s" }
                        );
                    }
                    if let Some(d) =
                        conductor_core::usage::admission::get_run_admission(conn, &run.id)?
                    {
                        println!(
                            "  {}",
                            conductor_core::usage::admission::render_run_admission(&d)
                        );
                    }
                    if let Some(line) =
                        conductor_core::usage::limit::render_usage_limit(&run, chrono::Utc::now())
                    {
                        println!("  {line}");
                    }
                    if let Some(ref summary) = run.result_summary {
                        println!("\n{summary}");
                    }
                    let run_chain = conductor_core::workflow::run_chain_if_failed(conn, &run);
                    if let Some(cause) = conductor_core::workflow::format_failure_cause(&run_chain)
                    {
                        println!("\nCause: {cause}");
                    }

                    let steps = conductor_core::workflow::get_workflow_steps(conn, &run.id)?;
                    // The stuck signs of the run's steps (#4090), read once.
                    let stuck_signs =
                        conductor_core::workflow::stuck_signs::signs_of_run_tree_or_none(
                            conn, &run.id,
                        );
                    // The pool of each running or waiting step (#4189), read once.
                    let pools = StepPools::now_if(conn, steps.iter().any(is_active_step))?;
                    // The keys that answered the gates (#4536), read once.
                    let answered: Vec<(&str, &str)> = steps
                        .iter()
                        .filter(|step| step.gate_approved_by.is_some())
                        .map(|step| (step.workflow_run_id.as_str(), step.id.as_str()))
                        .collect();
                    let keys = conductor_core::queue::gate_keys(conn, &answered)?;
                    if !steps.is_empty() {
                        println!("\nSteps:");
                        for step in &steps {
                            // An attempt stopped at its turn limit that went on isn't a failure
                            // (#4089).
                            let continued =
                                conductor_core::workflow::turn_limit::continued_after(step, &steps);
                            println!("{}", step_header_line_as(step, continued));
                            if let Some(ref started) = step.started_at {
                                print!("        started: {started}");
                                if let Some(ref ended) = step.ended_at {
                                    print!("  ended: {ended}");
                                }
                                println!();
                            }
                            if is_active_step(step) {
                                let pool =
                                    pools.pool_of(conn, &step.workflow_run_id, &step.step_name)?;
                                println!("        pool: {}", pool.as_deref().unwrap_or("none"));
                            }
                            if let Some(line) = step_progress_line(step, chrono::Utc::now()) {
                                println!("{line}");
                            }
                            if let Some(line) = step_wait_line(step) {
                                println!("{line}");
                            }
                            let key = keys.get(&step.id).map(|key| key.name.as_str());
                            if let Some(line) = step_gate_line(step, key) {
                                println!("{line}");
                            }
                            for line in step_stuck_lines(step, &stuck_signs) {
                                println!("{line}");
                            }
                            if step.retry_count > 0 {
                                println!("        retries: {}", step.retry_count);
                            }
                            if let Some(ref expr) = step.condition_expr {
                                let met = step
                                    .condition_met
                                    .map(|b| if b { "true" } else { "false" })
                                    .unwrap_or("(unevaluated)");
                                println!("        condition: {expr} => {met}");
                            }
                            if let Some(ref markers) = step.markers_out {
                                println!("        markers: {markers}");
                            }
                            if let Some(ref ctx) = step.context_out {
                                if !ctx.is_empty() {
                                    println!("        context: {ctx}");
                                }
                            }
                            if let Some(ref result) = step.result_text {
                                if !result.is_empty() {
                                    println!("        result: {result}");
                                }
                            }
                            if let Some(ref err) = step.step_error {
                                if !err.is_empty() {
                                    println!("        validation error: {err}");
                                }
                            }
                            if let Some(excerpt) =
                                conductor_core::workflow::step_output_error_excerpt(conn, step)
                            {
                                println!("        {excerpt}");
                            }
                            if let Some(block) = conductor_core::workflow::script_stderr_block(
                                step,
                                "conductor workflow step-log",
                                "        ",
                            ) {
                                print!("{block}");
                            }
                            if let Some(line) = step_child_run_line(step) {
                                println!("{line}");
                            }
                            print!(
                                "{}",
                                conductor_core::workflow::render_step_failure_tree(
                                    conn, step, &run_chain, 8
                                )
                            );
                            // foreach fan-out progress
                            if step.role == "foreach" {
                                if let Some(total) = step.fan_out_total {
                                    println!(
                                        "        fan-out: {}/{} completed  ({} failed, {} skipped)",
                                        step.fan_out_completed,
                                        total,
                                        step.fan_out_failed,
                                        step.fan_out_skipped,
                                    );
                                }
                            }
                        }
                    }
                }
                None => {
                    println!("Workflow run not found: {id}");
                }
            }
        }
        cmd @ WorkflowCommands::Validate { .. } => validate(cmd, Some(conn), config)?,
        cmd @ WorkflowCommands::Diagram { .. } => diagram(cmd, Some(conn), config)?,
        WorkflowCommands::Resume {
            id,
            from_step,
            model,
            restart,
            force,
            max_turns,
            after,
        } => {
            if let Some(after) = after {
                return run_usage_waiter(conn, config, &id, &after);
            }
            let _process_guard = register_foreground_run();
            if restart {
                println!("Restarting workflow run {id} from the beginning...");
            } else if let Some(ref step) = from_step {
                println!("Resuming workflow run {id} from step '{step}'...");
            } else {
                println!("Resuming workflow run {id}...");
            }

            let options = ResumeOptions {
                step: from_step,
                model,
                runtime: None,
                restart,
                force,
                max_turns,
            };
            let start = match resume_run(conn, config, &id, &options) {
                Ok(resumed) => match resumed.into_caller() {
                    Ok(start) => start,
                    Err(message) => {
                        println!("{message}");
                        return Ok(());
                    }
                },
                Err(e) => {
                    eprintln!("Workflow resume failed: {e}");
                    std::process::exit(1);
                }
            };
            if start.run_id != id {
                println!("Its root run {} is resumed.", start.run_id);
            }
            let resume_input = conductor_core::workflow::WorkflowResumeInput {
                model: start.options.model.as_deref(),
                from_step: start.options.step.as_deref(),
                restart: start.options.restart,
                ..cli_resume_input(config, &start.run_id, start.usage_admission.clone())
            };

            match conductor_core::workflow::resume_workflow(&resume_input) {
                Ok(result) if result.suspended.is_some() => follow_suspended(conn, &result)?,
                Ok(result) => {
                    let metrics = result
                        .extensions
                        .get::<conductor_core::workflow::LlmRunMetrics>();
                    let total_cost = metrics
                        .as_ref()
                        .and_then(|m| m.total_cost_usd)
                        .unwrap_or(0.0);
                    let total_turns = metrics.as_ref().and_then(|m| m.total_turns).unwrap_or(0);
                    println!(
                        "\nTotal: ${:.4}, {} turns, {:.1}s",
                        total_cost,
                        total_turns,
                        result.total_duration_ms as f64 / 1000.0
                    );
                    if result.all_succeeded {
                        println!("Workflow resumed and completed successfully.");
                    } else if let Some(reason) =
                        conductor_core::workflow::result_stop_reason(&result)
                    {
                        eprintln!("Workflow resumed and stopped: {reason}");
                        std::process::exit(1);
                    } else {
                        eprintln!("Workflow resumed but finished with failures.");
                        std::process::exit(1);
                    }
                }
                Err(e) => {
                    eprintln!("Workflow resume failed: {e}");
                    std::process::exit(1);
                }
            }
        }
        WorkflowCommands::LaunchDetached { notify_fd } => {
            #[cfg(unix)]
            launch_detached(config, notify_fd)?;
            #[cfg(not(unix))]
            {
                let _ = notify_fd;
                anyhow::bail!("launch-detached is only supported on Unix systems");
            }
        }
        WorkflowCommands::Cancel { id } => {
            match conductor_core::workflow::cancel_run(conn, &id, "Cancelled by user") {
                Ok(outcome) => println!("Workflow run {id} {}", outcome.describe()),
                Err(e) => {
                    eprintln!("Failed to cancel workflow run {id}: {e}");
                    std::process::exit(1);
                }
            }
        }
        WorkflowCommands::Pause { id, reason } => {
            let by = conductor_core::queue::local_person("cli");
            match conductor_core::queue::pause_run(conn, &id, &by, reason.as_deref()) {
                Ok(paused) => println!("{}", paused.message),
                Err(e) => {
                    eprintln!("Failed to pause workflow run {id}: {e}");
                    std::process::exit(1);
                }
            }
        }
        WorkflowCommands::Dismiss { id, undo } => {
            match conductor_core::workflow::dismiss_run(conn, &id, !undo) {
                Ok(_) if undo => println!("Workflow run {id} no longer dismissed."),
                Ok(_) => println!("Workflow run {id} dismissed."),
                Err(e) => {
                    let verb = if undo {
                        "undo the dismissal of"
                    } else {
                        "dismiss"
                    };
                    eprintln!("Failed to {verb} workflow run {id}: {e}");
                    std::process::exit(1);
                }
            }
        }
        WorkflowCommands::GateApprove {
            run_id,
            ticket,
            step_id,
            actor,
        } => {
            let answer = GateAnswer::Approve {
                feedback: None,
                selections: None,
            };
            let holder = GateHolder::new(run_id.as_deref(), ticket.as_deref())?;
            answer_named_gate(
                conn,
                config,
                holder,
                step_id.as_deref(),
                answer,
                "approved",
                actor,
            )?;
        }
        WorkflowCommands::GateReject {
            run_id,
            ticket,
            step_id,
            feedback,
            actor,
        } => {
            // The engine decides what the rejection does: it fails the run, or with
            // `on_reject = continue` goes on (#3724). Failing the run here as well would
            // break a gate that continues.
            let answer = GateAnswer::Reject {
                feedback: feedback.as_deref(),
            };
            let holder = GateHolder::new(run_id.as_deref(), ticket.as_deref())?;
            answer_named_gate(
                conn,
                config,
                holder,
                step_id.as_deref(),
                answer,
                "rejected",
                actor,
            )?;
        }
        WorkflowCommands::GateFeedback {
            run_id,
            step_id,
            feedback,
            actor,
        } => {
            let answer = GateAnswer::Approve {
                feedback: Some(&feedback),
                selections: None,
            };
            let holder = GateHolder::Run(&run_id);
            let done = "approved with feedback";
            answer_named_gate(
                conn,
                config,
                holder,
                step_id.as_deref(),
                answer,
                done,
                actor,
            )?;
        }
        WorkflowCommands::Purge { run, dry_run, .. } if !run.is_empty() => {
            let ids: Vec<&str> = run.iter().map(String::as_str).collect();
            let count = conductor_core::workflow::purge_runs(conn, &ids, dry_run)?;
            if dry_run {
                println!("Would purge {count} workflow run(s) (including child runs) (dry run).");
            } else {
                println!("Purged {count} workflow run(s) (including child runs).");
            }
        }
        WorkflowCommands::Purge {
            repo,
            status,
            dry_run,
            run: _,
        } => {
            const ALLOWED: &[&str] = &["completed", "failed", "cancelled", "stopped"];
            let status_val = status.as_deref().unwrap_or("all");
            let statuses: Vec<&str> = if status_val == "all" {
                ALLOWED.to_vec()
            } else if ALLOWED.contains(&status_val) {
                vec![status_val]
            } else {
                anyhow::bail!(
                    "Unknown status '{status_val}'. Allowed values: completed, failed, cancelled, stopped, all"
                );
            };

            let repo_id: Option<String> = if let Some(slug) = &repo {
                let repo_mgr = RepoManager::new(conn, config);
                let r = repo_mgr.get_by_slug(slug)?;
                Some(r.id)
            } else {
                None
            };
            if dry_run {
                let count =
                    conductor_core::workflow::purge_count(conn, repo_id.as_deref(), &statuses)?;
                println!("Would purge {count} workflow run(s) (dry run).");
            } else {
                let count = conductor_core::workflow::purge(conn, repo_id.as_deref(), &statuses)?;
                println!("Purged {count} workflow run(s).");
            }
        }
        WorkflowCommands::TemplateList => {
            use conductor_core::workflow_template::list_embedded_templates;
            let templates = list_embedded_templates();
            if templates.is_empty() {
                println!("No workflow templates available.");
            } else {
                println!(
                    "{:<20} {:<10} {:<15} DESCRIPTION",
                    "NAME", "VERSION", "TARGETS"
                );
                for t in &templates {
                    let targets = if t.metadata.target_types.is_empty() {
                        "any".to_string()
                    } else {
                        t.metadata.target_types.join(", ")
                    };
                    println!(
                        "{:<20} {:<10} {:<15} {}",
                        t.metadata.name, t.metadata.version, targets, t.metadata.description
                    );
                }
            }
        }
        WorkflowCommands::TemplateShow { name } => {
            use conductor_core::workflow_template::get_embedded_template;
            match get_embedded_template(&name) {
                Some(t) => {
                    println!("Name:        {}", t.metadata.name);
                    println!("Version:     {}", t.metadata.version);
                    println!("Description: {}", t.metadata.description);
                    if !t.metadata.target_types.is_empty() {
                        println!("Targets:     {}", t.metadata.target_types.join(", "));
                    }
                    if !t.metadata.hints.is_empty() {
                        println!("\nHints:");
                        for h in &t.metadata.hints {
                            println!("  - {h}");
                        }
                    }
                    println!("\n--- Template Body ---\n");
                    println!("{}", t.body);
                }
                None => {
                    eprintln!("Template '{name}' not found. Run `conductor workflow template-list` to see available templates.");
                    std::process::exit(1);
                }
            }
        }
        WorkflowCommands::FromTemplate {
            template,
            repo,
            worktree,
        } => {
            use conductor_core::workflow_template::{
                build_instantiation_prompt, collect_existing_workflow_names, get_embedded_template,
            };

            let tmpl = get_embedded_template(&template).ok_or_else(|| {
                anyhow::anyhow!("Template '{template}' not found. Run `conductor workflow template-list` to see available templates.")
            })?;

            let repo_mgr = RepoManager::new(conn, config);
            let r = repo_mgr.get_by_slug(&repo)?;

            let (working_dir, _worktree_id) = if let Some(ref wt_slug) = worktree {
                let wt_mgr = WorktreeManager::new(conn, config);
                let wt = wt_mgr.get_by_slug_or_branch(&r.id, wt_slug)?;
                (wt.path, Some(wt.id))
            } else {
                (r.local_path.clone(), None)
            };

            let existing_names = collect_existing_workflow_names(&working_dir, &r.local_path);

            let prompt_result = build_instantiation_prompt(&tmpl, &working_dir, &existing_names);

            println!(
                "Template: {} v{}",
                tmpl.metadata.name, tmpl.metadata.version
            );
            println!("Repo:     {repo}");
            if let Some(ref wt) = worktree {
                println!("Worktree: {wt}");
            }
            println!(
                "Output:   .conductor/workflows/{}",
                prompt_result.suggested_filename
            );
            println!(
                "\nAgent prompt has been prepared ({} chars).",
                prompt_result.prompt.len()
            );
            println!(
                "To instantiate, run this workflow with an agent that can write files in the repo."
            );
            println!("\n--- Prompt Preview (first 500 chars) ---\n");
            let preview: String = prompt_result.prompt.chars().take(500).collect();
            println!("{preview}…");
        }
        WorkflowCommands::UpgradeFromTemplate {
            template,
            repo,
            worktree,
        } => {
            use conductor_core::workflow_template::{
                build_upgrade_prompt, extract_template_version, get_embedded_template,
                template_slug,
            };

            let tmpl = get_embedded_template(&template)
                .ok_or_else(|| anyhow::anyhow!("Template '{template}' not found."))?;

            let repo_mgr = RepoManager::new(conn, config);
            let r = repo_mgr.get_by_slug(&repo)?;

            let working_dir = if let Some(ref wt_slug) = worktree {
                let wt_mgr = WorktreeManager::new(conn, config);
                let wt = wt_mgr.get_by_slug_or_branch(&r.id, wt_slug)?;
                wt.path
            } else {
                r.local_path.clone()
            };

            let suggested_name = template_slug(&tmpl.metadata.name);
            let wf_path = std::path::Path::new(&working_dir)
                .join(".conductor")
                .join("workflows")
                .join(format!("{suggested_name}.wf"));

            if !wf_path.exists() {
                anyhow::bail!(
                    "No existing workflow found at {}. Use `from-template` to create one first.",
                    wf_path.display()
                );
            }

            let current_content =
                std::fs::read_to_string(&wf_path).context("Failed to read existing workflow")?;

            let current_version =
                extract_template_version(&current_content).map(|(_, v)| v.to_string());

            if let Some(ref cv) = current_version {
                if cv == &tmpl.metadata.version {
                    println!(
                        "Workflow is already at template version {}. No upgrade needed.",
                        tmpl.metadata.version
                    );
                    return Ok(());
                }
                println!("Upgrading from v{cv} to v{}", tmpl.metadata.version);
            } else {
                println!(
                    "No version comment found. Upgrading to v{}",
                    tmpl.metadata.version
                );
            }

            let prompt_result = build_upgrade_prompt(
                &tmpl,
                &current_content,
                current_version.as_deref(),
                &working_dir,
            );

            println!(
                "Agent prompt prepared ({} chars).",
                prompt_result.prompt.len()
            );
            println!("\n--- Prompt Preview (first 500 chars) ---\n");
            let preview: String = prompt_result.prompt.chars().take(500).collect();
            println!("{preview}…");
        }
    }
    Ok(())
}

/// The `workflow wait` flags, shared by `workflow wait` and `workflow run --wait`.
#[derive(Debug, Clone, Copy)]
struct WaitArgs {
    timeout: Option<u64>,
    stall_after: Option<u64>,
    through_gates: bool,
    json: bool,
}

/// How `workflow run` starts the run it resolved.
#[derive(Debug, Clone, Copy)]
enum LaunchMode {
    /// Run it in this process and report the result.
    Foreground,
    /// This is the re-executed child of `--background` / `--wait`: start the
    /// run, report its ID on the fd, drive it to completion.
    Child(i32),
    /// `--background`: start a detached child, print the run ID, exit.
    Background,
    /// `--wait`: start a detached child, print the run ID line, then wait on
    /// the run like `workflow wait`.
    Wait(WaitArgs),
}

/// Start a resolved `workflow run` as `mode` says. Every registered target
/// (worktree, `<repo> --pr N`, `--repo`, `--ticket`, `--workflow-run`) goes
/// through here, so `--background` and `--wait` behave the same for each.
/// `header` is printed before a foreground run only.
fn launch_run(
    conn: &Connection,
    config: &Config,
    mode: &LaunchMode,
    workflow: conductor_core::workflow::WorkflowDef,
    target: ExecTarget,
    opts: ExecOptions,
    header: &str,
) -> Result<()> {
    match *mode {
        LaunchMode::Foreground => {
            println!("{header}");
            if !opts.exec_config.dry_run {
                say_when_pool_is_full(conn, config, &workflow.name, target.repo_id.as_deref());
            }
            run_and_report(conn, exec_params(config, workflow, target, opts))
        }
        #[cfg(unix)]
        LaunchMode::Child(fd) => crate::background::run_as_background_child(
            exec_params(config, workflow, target, opts),
            None,
            fd,
        ),
        #[cfg(unix)]
        LaunchMode::Background | LaunchMode::Wait(_) => {
            use conductor_core::error::ConductorError;
            // Check here, not in the child: the probe can take longer than
            // the 30 s the parent waits for the run ID.
            let mut extra: Vec<std::ffi::OsString> = Vec::new();
            if !opts.exec_config.dry_run {
                if let conductor_core::workflow::UsageAdmission::Check { force } =
                    &opts.usage_admission
                {
                    let decision = match conductor_core::usage::admission::admit_workflow(
                        conn,
                        config,
                        &workflow,
                        target.repo_id.as_deref(),
                        &target.repo_path,
                        &target.working_dir,
                        *force,
                    ) {
                        Ok(d) => d,
                        // `--wait` callers tell a refusal (no run exists) from a
                        // run's outcome by its own exit code.
                        Err(e @ ConductorError::UsageAdmissionRefused(_))
                            if matches!(mode, LaunchMode::Wait(_)) =>
                        {
                            eprintln!("Error: {e}");
                            std::process::exit(e.exit_code());
                        }
                        Err(e) => return Err(e.into()),
                    };
                    extra.push("--usage-admission".into());
                    extra.push(serde_json::to_string(&decision)?.into());
                }
            }
            if !opts.exec_config.dry_run {
                say_when_pool_is_full(conn, config, &workflow.name, target.repo_id.as_deref());
            }
            let run_id = crate::background::spawn_background_workflow(&extra)?;
            match *mode {
                LaunchMode::Wait(args) => {
                    use std::io::Write;
                    if args.json {
                        println!("{}", serde_json::json!({ "run_id": run_id }));
                    } else {
                        println!("run_id: {run_id}");
                    }
                    // A caller reading the output as it arrives gets the ID now.
                    std::io::stdout().flush()?;
                    wait_and_report(conn, &run_id, args)
                }
                _ => {
                    println!("{run_id}");
                    Ok(())
                }
            }
        }
        #[cfg(not(unix))]
        _ => anyhow::bail!("--background and --wait are only supported on Unix systems"),
    }
}

/// `workflow wait`: wait on `run_id`, print the summary (text or JSON), and exit
/// with the outcome's code when it is not 0.
fn wait_and_report(conn: &Connection, run_id: &str, args: WaitArgs) -> Result<()> {
    let opts = conductor_core::workflow::WaitOptions::with_overrides(
        args.timeout.map(std::time::Duration::from_secs),
        args.stall_after.map(std::time::Duration::from_secs),
        args.through_gates,
    );
    let summary = conductor_core::workflow::wait_for_workflow_run(conn, run_id, &opts)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        print!(
            "{}",
            conductor_core::workflow::format_wait_summary(&summary)
        );
    }
    let code = summary.outcome.exit_code();
    if code != 0 {
        use std::io::Write;
        let _ = std::io::stdout().flush();
        std::process::exit(code);
    }
    Ok(())
}

/// Say on stderr that the run about to start waits for a place, when its pool is full. The first
/// line on stdout stays the run ID. Only a note: the run starts also when this can't be read.
fn say_when_pool_is_full(conn: &Connection, config: &Config, workflow: &str, repo: Option<&str>) {
    let now = chrono::Utc::now();
    let pools = &config.queue;
    match conductor_core::queue::pools::full_pool_note(conn, pools, workflow, repo, now) {
        Ok(Some(note)) => eprintln!("{note}"),
        Ok(None) => {}
        Err(e) => tracing::warn!("looking up the run's pool failed: {e}"),
    }
}

/// Follow a run that left this process to wait for a pool place, like `workflow wait`, and end
/// with its result. Whoever gives it the place goes on with it in a process of its own.
fn follow_suspended(
    conn: &Connection,
    result: &conductor_core::workflow::WorkflowResult,
) -> Result<()> {
    let run_id = &result.workflow_run_id;
    // A paused run (#3911) goes on only when a person resumes it, in a process of its own: this
    // one ends, so that the resume runs on the installed build.
    if result.suspended.as_ref().is_some_and(|s| s.is_paused()) {
        if let Some(wait) = conductor_core::workflow::result_wait(result) {
            println!("The run {wait}.");
        }
        return Ok(());
    }
    if let Some(wait) = conductor_core::workflow::result_wait(result) {
        eprintln!(
            "The run {wait}. From here on this only watches it: Ctrl-C doesn't stop it \
             (`conductor workflow cancel {run_id}` does)."
        );
    }
    let args = WaitArgs {
        timeout: None,
        stall_after: None,
        // As when the run goes on in this process.
        through_gates: true,
        json: false,
    };
    wait_and_report(conn, run_id, args)
}

/// Execute a workflow and report the result.
fn run_and_report(
    conn: &Connection,
    input: conductor_core::workflow::WorkflowExecStandalone,
) -> Result<()> {
    let result = conductor_core::workflow::execute_workflow_standalone(&input)
        .map_err(|e| anyhow::anyhow!("Workflow execution failed: {e}"))?;
    if result.suspended.is_some() {
        return follow_suspended(conn, &result);
    }
    report_workflow_result(result);
    Ok(())
}

/// Record the current user's answer to the gate `step_id` and print what happened. A refused
/// answer (no step ID, or not a waiting gate any more) is the error, and changes nothing. The
/// answer is recorded as [`Caller::from_cli`](conductor_core::queue::Caller::from_cli) says,
/// and an agent's is checked against the watch mode and the repo's policy (#3999). An agent's
/// answer is stored and printed as `agent for <user>`, a person's as their name (#4512).
fn answer_named_gate(
    conn: &Connection,
    config: &Config,
    holder: GateHolder<'_>,
    step_id: Option<&str>,
    answer: GateAnswer<'_>,
    done: &str,
    actor: crate::commands::ActorArg,
) -> Result<()> {
    let user = std::env::var("USER").unwrap_or_else(|_| "cli".to_string());
    let caller = actor.caller(config);
    let by = caller.answerer(&user);
    let gate = answer_held_gate(conn, holder, step_id, &by, answer, caller)?;
    println!("Gate '{}' {done} by {by}.", gate.step_name);
    // The answered run may wait for a free queue slot (#3801) or another merge (#3855).
    if let Some(message) = gate.after.message() {
        println!("{message}");
    }
    Ok(())
}

/// `gate: <type>` detail line for a gate step, with the step ID an answer needs while it waits.
/// The gate line of `step` in run-show: who answered it, with the name of the server key the
/// answer came with (`key`, #4536) as `sam (iPhone)`, or the step ID while it waits.
fn step_gate_line(
    step: &conductor_core::workflow::WorkflowRunStep,
    key: Option<&str>,
) -> Option<String> {
    use conductor_core::queue::answerer_with_key;
    use conductor_core::workflow::{gate_type_or_name, is_gate_step, is_waiting_gate};
    if !is_gate_step(step) {
        return None;
    }
    let by = step
        .gate_approved_by
        .as_deref()
        .map(|by| answerer_with_key(by, key));
    let state = match (&step.gate_approved_at, by) {
        (Some(at), Some(by)) => format!(" (approved by {by} at {at})"),
        (Some(at), None) => format!(" (approved {at})"),
        (None, _) if is_waiting_gate(step) => format!(" (waiting, step ID {})", step.id),
        // Only an approval has a time; an answered gate without one was rejected.
        (None, Some(by)) if step.status.is_terminal() => format!(" (rejected by {by})"),
        (None, _) => String::new(),
    };
    Some(format!("        gate: {}{state}", gate_type_or_name(step)))
}

/// `[marker] name (role[ [commit]][, child <id>]) iter=N` header for a step in run-show.
///
/// The child run ID is shown only for `call workflow` steps; other steps' `child_run_id`
/// is an agent run ID (see [`step_child_run_line`]).
#[cfg(test)]
fn step_header_line(step: &conductor_core::workflow::WorkflowRunStep) -> String {
    step_header_line_as(step, None)
}

/// [`step_header_line`], with `[continued after N turns]` as the marker of an attempt that stopped
/// at its turn limit after `continued` turns and went on (#4089).
fn step_header_line_as(
    step: &conductor_core::workflow::WorkflowRunStep,
    continued: Option<u32>,
) -> String {
    let marker = match continued {
        Some(turns) => conductor_core::workflow::turn_limit::continued_label(turns),
        None => step.status.short_label().to_string(),
    };
    let commit_flag = if step.can_commit { " [commit]" } else { "" };
    let iter_label = if step.iteration > 0 {
        format!(" iter={}", step.iteration)
    } else {
        String::new()
    };
    let child_label = match (&step.child_run_id, is_workflow_call_step(step)) {
        (Some(child), true) => format!(", child {child}"),
        _ => String::new(),
    };
    format!(
        "  [{marker}] {} ({}{commit_flag}{child_label}){iter_label}",
        step.step_name, step.role
    )
}

/// `stuck: <what was seen>` for each stuck sign the attempt `step` saw (#4090): a warning, not a
/// state.
fn step_stuck_lines(
    step: &conductor_core::workflow::WorkflowRunStep,
    signs: &[conductor_core::workflow::stuck_signs::StuckSignSeen],
) -> Vec<String> {
    conductor_core::workflow::stuck_signs::signs_for_step(signs, &step.id)
        .map(|s| format!("        {}", s.line()))
        .collect()
}

/// `child run: <id>` detail line for steps whose `child_run_id` is not a workflow run.
fn step_child_run_line(step: &conductor_core::workflow::WorkflowRunStep) -> Option<String> {
    match &step.child_run_id {
        Some(child) if !is_workflow_call_step(step) => Some(format!("        child run: {child}")),
        _ => None,
    }
}

#[cfg(test)]
mod render_tests {
    use super::*;
    use conductor_core::workflow::{WorkflowRunStep, WorkflowStepStatus};

    fn step(role: &str, child: Option<&str>) -> WorkflowRunStep {
        let conn = conductor_core::test_helpers::setup_db();
        conductor_core::test_helpers::insert_test_wf_run(&conn, "r", "wf", "failed", None);
        conductor_core::test_helpers::insert_test_wf_step(
            &conn,
            "s",
            "r",
            "build",
            role,
            "failed",
            0,
            "2026-01-01T00:00:01Z",
            child,
            Some("boom"),
        );
        let mut steps = conductor_core::workflow::get_workflow_steps(&conn, "r").unwrap();
        let mut step = steps.remove(0);
        step.status = WorkflowStepStatus::Failed;
        step
    }

    #[test]
    fn call_step_header_shows_child_and_suppresses_child_run_line() {
        let s = step("workflow", Some("C1"));
        assert_eq!(step_header_line(&s), "  [FAIL] build (workflow, child C1)");
        assert_eq!(step_child_run_line(&s), None);
    }

    #[test]
    fn non_call_step_keeps_child_run_line_and_hides_child_in_header() {
        let s = step("actor", Some("A1"));
        assert_eq!(step_header_line(&s), "  [FAIL] build (actor)");
        assert_eq!(
            step_header_line_as(&s, Some(100)),
            "  [continued after 100 turns] build (actor)"
        );
        assert_eq!(
            step_child_run_line(&s).as_deref(),
            Some("        child run: A1")
        );
    }

    #[test]
    fn gate_line_has_the_step_id_only_while_the_gate_waits() {
        let mut s = step("gate", None);
        s.gate_type = Some("human_review".into());
        assert_eq!(
            step_gate_line(&s, None).as_deref(),
            Some("        gate: human_review")
        );
        s.status = WorkflowStepStatus::Waiting;
        assert_eq!(
            step_gate_line(&s, None).as_deref(),
            Some("        gate: human_review (waiting, step ID s)")
        );
        assert_eq!(step_gate_line(&step("actor", None), None), None);
    }

    #[test]
    fn gate_line_names_who_answered_with_the_key_beside_them() {
        let mut s = step("gate", None);
        s.gate_type = Some("human_review".into());
        s.gate_approved_by = Some("sam".into());
        s.gate_approved_at = Some("2026-12-28T14:32:00Z".into());
        s.status = WorkflowStepStatus::Completed;
        assert_eq!(
            step_gate_line(&s, Some("iPhone")).as_deref(),
            Some("        gate: human_review (approved by sam (iPhone) at 2026-12-28T14:32:00Z)")
        );
        assert_eq!(
            step_gate_line(&s, None).as_deref(),
            Some("        gate: human_review (approved by sam at 2026-12-28T14:32:00Z)")
        );
        s.gate_approved_at = None;
        s.status = WorkflowStepStatus::Failed;
        assert_eq!(
            step_gate_line(&s, Some("iPhone")).as_deref(),
            Some("        gate: human_review (rejected by sam (iPhone))")
        );
        s.gate_approved_by = None;
        s.gate_approved_at = Some("2026-12-28T14:32:00Z".into());
        assert_eq!(
            step_gate_line(&s, None).as_deref(),
            Some("        gate: human_review (approved 2026-12-28T14:32:00Z)"),
            "without a name, as before"
        );
    }

    #[test]
    fn a_stuck_sign_is_a_line_of_the_attempt_that_saw_it() {
        let s = step("actor", None);
        let seen = |step_id: &str| conductor_core::workflow::stuck_signs::StuckSignSeen {
            sign: conductor_core::workflow::stuck_signs::StuckSign::NoChange,
            run_id: "r".into(),
            step_name: "build".into(),
            iteration: 0,
            step_id: step_id.into(),
            agent_run_id: None,
            detail: "no change to the worktree in 20 turns (turns 1\u{2013}20)".into(),
            turn: 20,
            seen_at: "2026-01-01T00:00:02Z".into(),
        };
        assert_eq!(
            step_stuck_lines(&s, &[seen("s")]),
            ["        stuck (no_change): no change to the worktree in 20 turns (turns 1\u{2013}20)"]
        );
        assert!(step_stuck_lines(&s, &[seen("other")]).is_empty());
    }

    #[test]
    fn step_without_child_has_no_child_output() {
        let s = step("workflow", None);
        assert_eq!(step_header_line(&s), "  [FAIL] build (workflow)");
        assert_eq!(step_child_run_line(&s), None);
    }
}

#[cfg(test)]
mod active_tests {
    use super::*;
    use conductor_core::test_helpers::{
        insert_test_repo, insert_test_wf_run, insert_test_wf_step, setup_db,
    };

    /// A run that waits for a place names its pool and step (#4094); one that works waits on
    /// nothing.
    #[test]
    fn active_runs_say_what_they_wait_on() {
        let conn = setup_db();
        insert_test_repo(&conn, "repo1", "alpha", "/tmp/alpha");
        insert_test_wf_run(&conn, "waits", "ticket-to-pr", "waiting", None);
        insert_test_wf_run(&conn, "works", "ticket-to-pr", "running", None);
        insert_test_wf_run(&conn, "free", "review-pr", "running", None);
        let started = "2026-12-21T10:00:00Z";
        insert_test_wf_step(
            &conn, "s1", "works", "verify", "script", "running", 0, started, None, None,
        );
        insert_test_wf_step(
            &conn, "s2", "free", "lint", "script", "running", 0, started, None, None,
        );
        conductor_core::queue::give_step_a_place(&conn, "compute", "works", "verify");
        let item = conductor_core::queue::insert_item(&conn, "repo1", "1");
        conductor_core::queue::edit_item(&conn, &item, |item| {
            item.state = conductor_core::queue::QueueState::Gated;
            item.workflow_run_id = Some("waits".into());
        })
        .unwrap();
        conductor_core::queue::suspend_for_slot(&conn, "waits", "fix-verify");

        let runs = ["waits", "works", "free"].map(|id| {
            conductor_core::workflow::get_workflow_run(&conn, id)
                .unwrap()
                .unwrap()
        });
        let json = active_json(&conn, &runs, &[]).unwrap();
        assert_eq!(json["runs"][0]["id"], "waits");
        assert_eq!(
            json["runs"][0]["wait"]["resource"],
            serde_json::json!({
                "kind": "slot",
                "after_step": "fix-verify",
                "pool": "agent",
                "step": "fix-verify",
                "answered_gate": null,
            })
        );
        assert!(json["runs"][1]["wait"].is_null());
        assert_eq!(json["pending_usage_resumes"], serde_json::json!([]));
        // Each active step says its pool, `null` when it is in none (#4189).
        let step = |run: usize| json["runs"][run]["active_steps"][0].clone();
        assert_eq!(step(1)["step_name"], "verify");
        assert_eq!(step(1)["pool"], "compute");
        assert_eq!(step(2)["step_name"], "lint");
        assert_eq!(step(2)["pool"], serde_json::Value::Null);

        let page = RunPage::read(&conn, &runs, &[]).unwrap();
        assert_eq!(
            place_wait_line(page.wait(&conn, &runs[0]).as_ref()).as_deref(),
            Some("Waiting for a free queue slot (fix-verify)")
        );
        assert_eq!(place_wait_line(page.wait(&conn, &runs[1]).as_ref()), None);
    }

    /// `run-show` has what a running script says it waits for, in its JSON and its text, and
    /// `script_wait` is `null` once it clears it (#4616).
    #[test]
    fn a_shown_run_has_what_its_script_waits_for() {
        let conn = setup_db();
        insert_test_wf_run(&conn, "run1", "ticket-to-pr", "running", None);
        let started = "2026-12-31T18:00:00Z";
        insert_test_wf_step(
            &conn, "s1", "run1", "verify", "script", "running", 0, started, None, None,
        );
        conn.execute(
            "UPDATE workflow_run_steps SET script_wait = ?1 WHERE id = 's1'",
            [r#"{"kind":"person","message":"Allow access in the dialog on this Mac","since_at":"2026-12-31T18:02:11Z"}"#],
        )
        .unwrap();
        let json = run_show_json(&conn, "run1").unwrap();
        assert_eq!(
            json["steps"][0]["script_wait"],
            serde_json::json!({
                "kind": "person",
                "message": "Allow access in the dialog on this Mac",
                "since_at": "2026-12-31T18:02:11Z",
            })
        );
        let step = conductor_core::workflow::get_step_by_id(&conn, "s1")
            .unwrap()
            .unwrap();
        assert_eq!(
            step_wait_line(&step).as_deref(),
            Some("        waits for you: Allow access in the dialog on this Mac")
        );

        conn.execute(
            "UPDATE workflow_run_steps SET script_wait = NULL WHERE id = 's1'",
            [],
        )
        .unwrap();
        let json = run_show_json(&conn, "run1").unwrap();
        assert!(json["steps"][0]["script_wait"].is_null(), "{json}");
        let step = conductor_core::workflow::get_step_by_id(&conn, "s1")
            .unwrap()
            .unwrap();
        assert_eq!(step_wait_line(&step), None);
    }

    /// `run-show` has the progress a running script reported, and nothing for one that reported
    /// none (#4123).
    #[test]
    fn a_shown_run_has_its_steps_with_their_progress() {
        let conn = setup_db();
        insert_test_wf_run(&conn, "run1", "ticket-to-pr", "running", None);
        let started = "2026-12-23T10:00:00Z";
        for (id, name, status) in [
            ("s1", "build", "completed"),
            ("s2", "verify", "running"),
            ("s3", "lint", "running"),
        ] {
            insert_test_wf_step(
                &conn, id, "run1", name, "script", status, 0, started, None, None,
            );
        }
        conn.execute(
            "UPDATE workflow_run_steps SET last_output_at = '2026-12-23T11:59:48Z', \
             progress = '{\"doing\":\"UI tests\",\"done\":43,\"total\":74}' WHERE id = 's2'",
            [],
        )
        .unwrap();
        conductor_core::queue::give_step_a_place(&conn, "compute", "run1", "verify");

        let json = run_show_json(&conn, "run1").unwrap();
        assert_eq!(json["id"], "run1");
        assert_eq!(json["workflow_name"], "ticket-to-pr");
        let step = |id: &str| {
            let steps = json["steps"].as_array().unwrap();
            steps.iter().find(|s| s["id"] == id).unwrap()
        };
        assert_eq!(json["steps"].as_array().unwrap().len(), 3);
        assert_eq!(
            step("s2")["progress"],
            serde_json::json!({"doing": "UI tests", "done": 43, "total": 74})
        );
        assert_eq!(step("s2")["last_output_at"], "2026-12-23T11:59:48Z");
        assert_eq!(step("s2")["pool"], "compute");
        assert!(step("s3")["progress"].is_null());
        // A run's pool covers each of its active steps, so the pool is the run's.
        assert_eq!(step("s3")["pool"], "compute");
        assert!(step("s1").get("pool").is_none(), "it ended");

        let now = "2026-12-23T12:00:00Z".parse().unwrap();
        let line = |id: &str| {
            let step = conductor_core::workflow::get_step_by_id(&conn, id).unwrap();
            step_progress_line(&step.unwrap(), now)
        };
        assert_eq!(
            line("s2").as_deref(),
            Some("        progress: UI tests · 43 of 74 (last output 12s ago)")
        );
        assert_eq!(line("s3"), None);

        let error = run_show_json(&conn, "nope").unwrap_err().to_string();
        assert_eq!(error, "Workflow run not found: nope");
    }

    /// `run-show --json` has the `refused` field of a run a recipe refused, and no other stopped
    /// run has it (#4077).
    #[test]
    fn a_shown_refused_run_has_its_refusal_and_another_stopped_run_none() {
        let conn = setup_db();
        insert_test_wf_run(
            &conn,
            "run1",
            "verify-and-merge",
            "stopped",
            Some("refused: QA merges release PRs"),
        );
        insert_test_wf_run(
            &conn,
            "run2",
            "verify-and-merge",
            "stopped",
            Some("not merged: verification failed: x"),
        );
        let json = run_show_json(&conn, "run1").unwrap();
        assert_eq!(
            json["refused"],
            serde_json::json!({"reason": "QA merges release PRs"})
        );
        assert_eq!(json["stop_reason"], "refused: QA merges release PRs");
        let json = run_show_json(&conn, "run2").unwrap();
        assert!(json.get("refused").is_none(), "{json}");
    }
}

#[cfg(test)]
mod step_log_cli_tests {
    use crate::commands::{Cli, Commands, WorkflowCommands};
    use clap::Parser;
    use conductor_core::workflow::StepLogMode;

    /// Parse `conductor workflow step-log ...` and return its (mode, lines) arguments.
    fn parse(extra: &[&str]) -> Result<(String, Option<usize>), clap::Error> {
        let mut argv = vec!["conductor", "workflow", "step-log", "run1", "plan"];
        argv.extend_from_slice(extra);
        match Cli::try_parse_from(argv)?.command {
            Commands::Workflow {
                command:
                    WorkflowCommands::StepLog {
                        run_id,
                        step_name,
                        mode,
                        lines,
                    },
            } => {
                assert_eq!((run_id.as_str(), step_name.as_str()), ("run1", "plan"));
                Ok((mode, lines))
            }
            _ => panic!("expected workflow step-log"),
        }
    }

    #[test]
    fn mode_defaults_to_result() {
        let (mode, lines) = parse(&[]).unwrap();
        assert_eq!(mode, "result");
        assert_eq!(lines, None);
        assert_eq!(
            StepLogMode::parse(Some(&mode), lines).unwrap(),
            StepLogMode::Result
        );
    }

    #[test]
    fn mode_and_lines_flags_are_parsed() {
        let (mode, lines) = parse(&["--mode", "tail", "--lines", "50"]).unwrap();
        assert_eq!((mode.as_str(), lines), ("tail", Some(50)));
        assert_eq!(
            StepLogMode::parse(Some(&mode), lines).unwrap(),
            StepLogMode::Tail { lines: 50 }
        );
    }

    #[test]
    fn prompt_mode_is_accepted() {
        let (mode, lines) = parse(&["--mode", "prompt"]).unwrap();
        assert_eq!(
            StepLogMode::parse(Some(&mode), lines).unwrap(),
            StepLogMode::Prompt
        );
    }

    #[test]
    fn invalid_mode_is_rejected_by_the_handler_parse() {
        let (mode, lines) = parse(&["--mode", "bogus"]).unwrap();
        let err = StepLogMode::parse(Some(&mode), lines).unwrap_err();
        assert!(err.to_string().contains("Invalid mode 'bogus'"), "{err}");
    }

    #[test]
    fn non_numeric_lines_is_a_parse_error() {
        assert!(parse(&["--lines", "many"]).is_err());
    }
}

/// One smoke target's result: printed as the human lines or, with `--json`,
/// as one JSON object.
#[derive(serde::Serialize)]
struct SmokeReport {
    workflow: String,
    status: SmokeStatus,
    run_id: Option<String>,
    stopped_at: Option<SmokeStopJson>,
    warnings: Vec<String>,
    /// Non-blocking notes from static validation, such as optional hooks no layer fills.
    info: Vec<String>,
    error: Option<String>,
    missing_inputs: Vec<String>,
    /// The human result line and the `SMOKE WARN` lines, exactly as printed
    /// without `--json`.
    #[serde(skip)]
    human_lines: Vec<String>,
}

#[derive(serde::Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
enum SmokeStatus {
    Pass,
    Fail,
    Skip,
}

#[derive(serde::Serialize)]
struct SmokeStopJson {
    workflow: String,
    step: String,
    kind: String,
}

impl SmokeReport {
    fn new(workflow: &str, status: SmokeStatus) -> Self {
        Self {
            workflow: workflow.to_string(),
            status,
            run_id: None,
            stopped_at: None,
            warnings: Vec::new(),
            info: Vec::new(),
            error: None,
            missing_inputs: Vec::new(),
            human_lines: Vec::new(),
        }
    }
}

impl SmokeReport {
    /// A failed report carrying `error`.
    fn failed(workflow: &str, error: String) -> Self {
        let mut report = Self::new(workflow, SmokeStatus::Fail);
        report.error = Some(error);
        report
    }
}

fn print_smoke_json(report: &SmokeReport) {
    match serde_json::to_string(report) {
        Ok(line) => println!("{line}"),
        Err(e) => eprintln!("could not serialize smoke report: {e}"),
    }
}

/// The workflow's static-check entry when it failed them (so its failure is
/// already counted and it has no smoke).
fn static_failure_entry<'a>(
    result: &'a conductor_core::workflow::BatchValidationResult,
    wf: &conductor_core::workflow::WorkflowDef,
) -> Option<&'a conductor_core::workflow::WorkflowValidationEntry> {
    result
        .entries
        .iter()
        .find(|e| e.name == wf.name && !e.errors.is_empty())
}

/// The non-blocking static-validation notes of `wf` (empty when it has no entry).
fn static_info(
    result: &conductor_core::workflow::BatchValidationResult,
    wf: &conductor_core::workflow::WorkflowDef,
) -> Vec<String> {
    result
        .entries
        .iter()
        .find(|e| e.name == wf.name)
        .map(|e| e.info.clone())
        .unwrap_or_default()
}

/// Smoke-start one workflow and build its report.
fn smoke_one(
    conn: &Connection,
    config: &Config,
    workflow: &conductor_core::workflow::WorkflowDef,
    target: &ExecTarget,
    base_inputs: &std::collections::HashMap<String, String>,
    skip_unfillable: bool,
) -> SmokeReport {
    use conductor_core::workflow::SmokeResult;

    let mut target = target.clone();
    let mut inputs = base_inputs.clone();
    // The ticket the run is about: the worktree's linked ticket, else an
    // explicit `--input ticket_id=...` that names a known ticket.
    if target.ticket_id.is_some() {
        conductor_core::workflow::fill_ticket_id_input(
            workflow,
            &mut inputs,
            target.ticket_id.as_deref(),
        );
    } else if let Some(tid) = inputs.get("ticket_id") {
        if TicketSyncer::new(conn).get_by_id(tid).is_ok() {
            target.ticket_id = Some(tid.clone());
        }
    }
    // Check required inputs only: defaults are filled (and checked) by the shared
    // run-start path, so the smoke exercises the same path as a real run.
    if let Some(report) = smoke_required_input_gate(workflow, &inputs, skip_unfillable) {
        return report;
    }

    let outcome = conductor_core::workflow::smoke_run_workflow(exec_params(
        config,
        workflow.clone(),
        target,
        ExecOptions {
            usage_admission: conductor_core::workflow::UsageAdmission::Skip,
            model: None,
            exec_config: WorkflowExecConfig::default(),
            inputs,
            extra_plugin_dirs: vec![],
            db_path: None,
        },
    ));
    let run = outcome
        .run_id
        .as_deref()
        .map(|id| format!("  (run {id})"))
        .unwrap_or_default();
    let mut report = SmokeReport::new(&workflow.name, SmokeStatus::Pass);
    report.run_id = outcome.run_id.clone();
    match outcome.result {
        SmokeResult::Passed {
            stopped_at: Some(point),
        } => {
            let kind = point.kind;
            let child = if point.workflow == workflow.name {
                String::new()
            } else {
                format!(" in '{}'", point.workflow)
            };
            report.human_lines.push(format!(
                "SMOKE PASS  {}  stopped at {kind} step '{}'{child}{run}",
                workflow.name, point.step
            ));
            report.stopped_at = Some(SmokeStopJson {
                workflow: point.workflow.clone(),
                step: point.step.clone(),
                kind: kind.to_string(),
            });
        }
        SmokeResult::Passed { stopped_at: None } => match &outcome.stop_reason {
            Some(reason) => report.human_lines.push(format!(
                "SMOKE PASS  {}  stopped on purpose before an agent step: {reason}{run}",
                workflow.name
            )),
            None => report.human_lines.push(format!(
                "SMOKE PASS  {}  ran to completion, no agent step{run}",
                workflow.name
            )),
        },
        SmokeResult::Failed { step, error } => {
            let at = step
                .as_ref()
                .map(|s| format!(" at step '{s}'"))
                .unwrap_or_default();
            report
                .human_lines
                .push(format!("SMOKE FAIL  {}{at}: {error}{run}", workflow.name));
            report.status = SmokeStatus::Fail;
            report.stopped_at = step.map(|s| SmokeStopJson {
                workflow: workflow.name.clone(),
                step: s,
                kind: "failed".to_string(),
            });
            report.error = Some(error.to_string());
        }
    }
    report.warnings = smoke_warnings(
        &workflow.name,
        &outcome.env_warnings,
        &outcome.env_scan_errors,
    );
    report.human_lines.extend(
        report
            .warnings
            .iter()
            .map(|t| smoke_warn_line(&workflow.name, t)),
    );
    report
}

/// The report (result line, status, every missing required input) when a smoke can't
/// start because a required input has no value: a skip when `skip_unfillable`,
/// else a failure. `None` when every required input is present.
fn smoke_required_input_gate(
    workflow: &conductor_core::workflow::WorkflowDef,
    inputs: &std::collections::HashMap<String, String>,
    skip_unfillable: bool,
) -> Option<SmokeReport> {
    let e = conductor_core::workflow::check_required_workflow_inputs(workflow, inputs).err()?;
    let (status, line) = if skip_unfillable {
        (
            SmokeStatus::Skip,
            format!("SMOKE SKIP  {}  ({e})", workflow.name),
        )
    } else {
        (
            SmokeStatus::Fail,
            format!("SMOKE FAIL  {}  start: {e}", workflow.name),
        )
    };
    let mut report = SmokeReport::failed(&workflow.name, e.to_string());
    report.status = status;
    report.missing_inputs =
        conductor_core::workflow::missing_required_workflow_inputs(workflow, inputs);
    report.human_lines = vec![line];
    Some(report)
}

/// The human `SMOKE WARN` line for one warning text.
fn smoke_warn_line(workflow_name: &str, text: &str) -> String {
    format!("SMOKE WARN  {workflow_name}  {text}")
}

/// The warning texts for a smoke outcome: one per unresolved script env
/// input (with an ` in '<child>'` suffix for a child workflow) and one per
/// scan error, so an incomplete scan never reads as a clean one.
fn smoke_warnings(
    workflow_name: &str,
    warnings: &[conductor_core::workflow::UnresolvedEnvInput],
    scan_errors: &[String],
) -> Vec<String> {
    let mut texts: Vec<String> = warnings
        .iter()
        .map(|w| {
            let child = if w.workflow == workflow_name {
                String::new()
            } else {
                format!(" in '{}'", w.workflow)
            };
            format!("{}{child}", w.describe())
        })
        .collect();
    texts.extend(
        scan_errors
            .iter()
            .map(|e| format!("script env scan incomplete: {e}")),
    );
    texts
}

#[cfg(test)]
mod smoke_warn_tests {
    use super::*;
    use conductor_core::workflow::UnresolvedEnvInput;

    fn warn(workflow: &str) -> UnresolvedEnvInput {
        UnresolvedEnvInput {
            workflow: workflow.into(),
            step: "s".into(),
            env_var: "E".into(),
            input: "opt".into(),
        }
    }

    fn warn_lines(
        name: &str,
        warnings: &[UnresolvedEnvInput],
        scan_errors: &[String],
    ) -> Vec<String> {
        smoke_warnings(name, warnings, scan_errors)
            .into_iter()
            .map(|t| smoke_warn_line(name, &t))
            .collect()
    }

    #[test]
    fn warn_line_has_child_suffix_only_for_a_child_workflow() {
        let lines = warn_lines("parent", &[warn("parent"), warn("child")], &[]);
        assert_eq!(
            lines[0],
            "SMOKE WARN  parent  script step 's' env E uses input 'opt', which has no value"
        );
        assert_eq!(
            lines[1],
            "SMOKE WARN  parent  script step 's' env E uses input 'opt', which has no value in 'child'"
        );
    }

    #[test]
    fn scan_errors_become_warn_lines() {
        let lines = warn_lines("wf", &[], &["run r1: could not read the run".into()]);
        assert_eq!(
            lines,
            vec!["SMOKE WARN  wf  script env scan incomplete: run r1: could not read the run"]
        );
    }

    fn wf_with_required(required: bool) -> conductor_core::workflow::WorkflowDef {
        let mut w = conductor_core::workflow::parse_workflow_str(
            "workflow wf {\n meta { trigger = \"manual\" targets = [\"worktree\"] }\n inputs { need }\n call some-agent\n}",
            "<test>",
        )
        .expect("test workflow should parse");
        // The parser makes a bare input required; only a hand-built def is optional.
        w.inputs[0].required = required;
        w
    }

    #[test]
    fn missing_required_input_skips_or_fails() {
        let w = wf_with_required(true);
        let none = std::collections::HashMap::new();
        let r = smoke_required_input_gate(&w, &none, true).unwrap();
        assert!(
            r.human_lines[0].starts_with("SMOKE SKIP  wf  (")
                && r.human_lines[0].contains("'need'"),
            "{:?}",
            r.human_lines
        );
        assert_eq!(r.status, SmokeStatus::Skip);
        assert_eq!(r.missing_inputs, vec!["need".to_string()]);
        let r = smoke_required_input_gate(&w, &none, false).unwrap();
        assert!(
            r.human_lines[0].starts_with("SMOKE FAIL  wf  start: ")
                && r.human_lines[0].contains("'need'"),
            "{:?}",
            r.human_lines
        );
        assert_eq!(r.status, SmokeStatus::Fail);
        assert_eq!(r.missing_inputs, vec!["need".to_string()]);
    }

    #[test]
    fn present_or_optional_input_passes_the_gate() {
        let have = std::collections::HashMap::from([("need".to_string(), "v".to_string())]);
        assert!(smoke_required_input_gate(&wf_with_required(true), &have, false).is_none());
        let none = std::collections::HashMap::new();
        assert!(smoke_required_input_gate(&wf_with_required(false), &none, false).is_none());
    }
}

#[cfg(test)]
mod script_dirs_tests {
    use super::*;

    #[test]
    fn registered_worktree_uses_worktree_then_repo() {
        let got = pick_script_dirs("/d".into(), Ok(Some(("/wt".into(), "/repo".into()))));
        assert_eq!(got, ("/wt".to_string(), "/repo".to_string()));
    }

    #[test]
    fn unregistered_dir_is_used_for_both() {
        let got = pick_script_dirs("/d".into(), Ok(None));
        assert_eq!(got, ("/d".to_string(), "/d".to_string()));
    }

    #[test]
    fn lookup_error_falls_back_to_dir() {
        let got = pick_script_dirs("/d".into(), Err(anyhow::anyhow!("db locked")));
        assert_eq!(got, ("/d".to_string(), "/d".to_string()));
    }

    #[test]
    fn db_lookup_selects_registered_worktree_and_unregistered_fallback() {
        let conn = conductor_core::test_helpers::create_test_conn();
        let config = Config::default();
        conductor_core::test_helpers::insert_test_repo(&conn, "r1", "repo", "/tmp/sd-main");
        conductor_core::test_helpers::insert_test_worktree(
            &conn,
            "w1",
            "r1",
            "feat-x",
            "/tmp/sd-wt/feat-x",
        );
        assert_eq!(
            template_script_dirs(Some(&conn), &config, "/tmp/sd-wt/feat-x".into()),
            ("/tmp/sd-wt/feat-x".to_string(), "/tmp/sd-main".to_string())
        );
        assert_eq!(
            template_script_dirs(Some(&conn), &config, "/tmp/sd-other".into()),
            ("/tmp/sd-other".to_string(), "/tmp/sd-other".to_string())
        );
        assert_eq!(
            template_script_dirs(None, &config, "/tmp/sd-wt/feat-x".into()),
            (
                "/tmp/sd-wt/feat-x".to_string(),
                "/tmp/sd-wt/feat-x".to_string()
            )
        );
    }
}
