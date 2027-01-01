use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use conductor_core::pipeline::{self, DriftReport};
use conductor_core::workflow::review_acceptance::{self, AcceptanceLookup, WithheldLookup};
use rusqlite::Connection;

use crate::commands::{
    ChangedFormat, CommitMessageFormat, HookContextFormat, PipelineCommands, PrBodySectionArg,
    RemovedTestsFormat, ReviewDeliveryArg, ReviewStateFormat, SchemaFileArg, VerifyConfigFormat,
    VerifyPlanFormat, VerifyResultAction, VerifyStageArg,
};

/// Run a `pipeline` subcommand and return the process exit code.
pub fn handle_pipeline(command: PipelineCommands) -> Result<i32> {
    match command {
        PipelineCommands::Drift {
            repo,
            base,
            since,
            json,
        } => {
            let config = conductor_core::config::load_config()?;
            let conn = open_db_or_warn();
            handle_drift(conn.as_ref(), &config, repo, base, since, json)
        }
        PipelineCommands::Fetch {
            version,
            repo,
            force,
            json,
        } => {
            let repo_root = match &repo {
                Some(_) => {
                    let config = conductor_core::config::load_config()?;
                    let conn = open_db_or_warn();
                    resolve_repo_root(conn.as_ref(), &config, &repo)?
                }
                // A version argument makes the repo irrelevant: don't require a git repo.
                None if version.is_some() => PathBuf::new(),
                None => resolve_repo_root(None, &Default::default(), &None)?,
            };
            handle_fetch(&repo_root, version, force, json)
        }
        PipelineCommands::VerifyConfig { repo, file, format } => {
            handle_verify_config(repo.as_deref(), file.as_deref(), format)
        }
        PipelineCommands::VerifyPlan {
            repo,
            file,
            base,
            paths,
            smokes_only,
            format,
        } => handle_verify_plan(
            repo.as_deref(),
            file.as_deref(),
            base,
            paths.as_deref(),
            smokes_only,
            format,
        ),
        PipelineCommands::Verify {
            stage,
            summary,
            defer,
            early,
            device_on_base,
            before_pr,
            passed_suites,
            base,
            repo,
            config,
        } => handle_verify(
            stage,
            summary,
            defer,
            early,
            device_on_base,
            before_pr,
            passed_suites,
            base,
            repo.as_deref(),
            config.as_deref(),
        ),
        PipelineCommands::DeviceOnBase {
            base,
            proof_files,
            repo,
            config,
        } => handle_device_on_base(
            &base,
            proof_files.as_deref(),
            repo.as_deref(),
            config.as_deref(),
        ),
        PipelineCommands::AcceptanceChecks {
            part,
            base,
            since,
            evidence,
            proof_tests,
            list,
            repo,
            config,
        } => {
            let root = verify_root(repo.as_deref());
            let (config, config_display) = verify_config_path(&root, config.as_deref());
            handle_acceptance_checks(&pipeline::AcceptanceOptions {
                config,
                config_display,
                base: verify_base(base),
                part: part.into(),
                since: since.filter(|s| !s.is_empty()),
                evidence,
                proof_tests,
                list,
                compute_places: compute_places(),
                step: env_non_empty(conductor_core::workflow::step_env::STEP_ENV),
                run_id: env_non_empty(conductor_core::workflow::step_env::RUN_ID_ENV),
                repo: root,
            })
        }
        PipelineCommands::QuickCheck {
            since,
            base,
            repo,
            config,
        } => handle_quick_check(&since, base, repo.as_deref(), config.as_deref()),
        PipelineCommands::VerifyResult {
            action,
            stage,
            step,
            repo,
        } => handle_verify_result(action, stage, step, repo.as_deref()),
        PipelineCommands::Changed {
            paths,
            glob,
            reviewers,
            repo,
            format,
        } => handle_changed(&paths, &glob, reviewers, repo.as_deref(), format),
        PipelineCommands::ReviewState {
            input,
            warnings_block,
            format,
        } => handle_review_state(input.as_deref(), warnings_block, format),
        PipelineCommands::PostedReviews {
            delivery,
            trusted_bots,
        } => handle_posted_reviews(delivery, &trusted_bots),
        PipelineCommands::PrFacts { input } => handle_pr_facts(&input),
        PipelineCommands::PrReadyCheck {
            facts,
            decision,
            rules,
            rules_exit,
        } => handle_pr_ready_check(&facts, &decision, &rules, rules_exit),
        PipelineCommands::ReviewBody => handle_review_body(),
        PipelineCommands::ReviewResult => handle_review_result(),
        PipelineCommands::ReviewScope {
            requested,
            since,
            paths,
            base,
            reviews,
            acceptance,
            force,
            allow_reuse,
        } => handle_review_scope(
            &pipeline::ScopeRequest {
                requested: requested.into(),
                since,
                paths,
                base,
                force,
                allow_reuse,
            },
            reviews.as_deref(),
            acceptance.as_deref(),
        ),
        PipelineCommands::HookContext {
            input,
            pr_number,
            pr_url,
            head_sha,
            format,
        } => handle_hook_context(
            input.as_deref(),
            pipeline::HookInputs {
                pr_number,
                pr_url,
                head_sha,
            },
            format,
        ),
        PipelineCommands::CommitMessage {
            pr_json,
            pr_number,
            issues,
            format,
        } => handle_commit_message(&pr_json, pr_number, issues, format),
        PipelineCommands::PrBody {
            input,
            section,
            replace_in,
            section_file,
            head,
        } => handle_pr_body(
            input.as_deref(),
            section,
            replace_in.as_deref(),
            section_file.as_deref(),
            head.as_deref(),
        ),
        PipelineCommands::RemovedTests {
            base,
            head,
            patterns_from,
            repo,
            format,
        } => handle_removed_tests(
            repo.as_deref(),
            &base,
            &head,
            patterns_from.as_deref(),
            format,
        ),
        PipelineCommands::ReviewAcceptance {
            gate_run,
            for_run,
            pr,
            head,
            withheld_review,
        } => match (withheld_review, for_run.as_deref(), pr) {
            (true, Some(for_run), Some(pr)) => handle_withheld_review(for_run, pr),
            _ => handle_review_acceptance(
                gate_run.as_deref(),
                for_run.as_deref(),
                pr,
                head.as_deref(),
            ),
        },
        PipelineCommands::AcceptedTests {
            gate_run,
            for_run,
            pr,
            head,
            base,
            patterns_from,
            repo,
        } => {
            let history = pipeline::TestHistory::new(
                repo.as_deref().unwrap_or(Path::new(".")),
                &base,
                patterns_from.as_deref(),
            );
            let state = match (gate_run, for_run, pr) {
                (Some(run_id), _, _) => gate_accepted_tests(&history, &run_id)?,
                (None, Some(run_id), Some(pr)) => {
                    let head = head.as_deref().unwrap_or("HEAD");
                    let repo = repo.as_deref().unwrap_or(Path::new("."));
                    pr_accepted_tests(&history, repo, &run_id, pr, head)?
                }
                _ => bail!("pass --gate-run, or --for-run with --pr"),
            };
            println!("{state}");
            Ok(0)
        }
        PipelineCommands::SchemaVersions {} => {
            for s in conductor_core::db::migrations::supported_schemas() {
                println!("{}\t{}\t{}", s.name, s.table, s.version);
            }
            Ok(0)
        }
        PipelineCommands::Schema { file } => {
            use conductor_core::settings_schema::{render, SettingsSchema};
            let kind = match file {
                SchemaFileArg::Pipeline => SettingsSchema::Pipeline,
                SchemaFileArg::Verify => SettingsSchema::Verify,
                SchemaFileArg::Config => SettingsSchema::Config,
            };
            print!("{}", render(kind));
            Ok(0)
        }
        PipelineCommands::Bump { .. } | PipelineCommands::Smoke { .. } => {
            bail!(
                "`pipeline bump` and `pipeline smoke` need the database and are dispatched after \
                 it opens"
            )
        }
    }
}

/// Run a `pipeline` subcommand that needs the database: `bump` or `smoke`.
pub fn handle_db_command(
    command: PipelineCommands,
    conn: &Connection,
    config: &conductor_core::config::Config,
) -> Result<i32> {
    match command {
        PipelineCommands::Smoke { .. } => handle_smoke_command(command, conn, config),
        _ => handle_bump_command(command, conn, config),
    }
}

/// Run `pipeline bump`, which needs the database for its worktree. Exit 0 when the PR was
/// opened (or with `--dry-run`), 1 when a check failed.
pub fn handle_bump_command(
    command: PipelineCommands,
    conn: &Connection,
    config: &conductor_core::config::Config,
) -> Result<i32> {
    let PipelineCommands::Bump {
        version,
        repo,
        ticket,
        from,
        dry_run,
        keep_stale,
        json,
    } = command
    else {
        bail!("not a pipeline bump command");
    };
    let slug = match repo {
        Some(slug) => slug,
        None => registered_repo_of_cwd(conn, config)?,
    };
    let exe = std::env::current_exe().context("cannot find the conductor executable")?;
    let checker = |worktree: &Path, ticket: Option<&str>| run_checks(&exe, worktree, ticket, &[]);
    let deps = pipeline::BumpDeps {
        download: &pipeline::http_download,
        cache_root: pipeline::base_cache_root(),
        release_url: pipeline::default_release_url(),
        release_lister: &pipeline::bump::list_releases_with_gh,
        checker: &checker,
        publisher: &pipeline::bump::publish_with_gh,
    };
    let opts = pipeline::BumpOptions {
        version,
        from_branch: from,
        ticket,
        dry_run,
        keep_stale,
    };
    let report = pipeline::run_bump(conn, config, &slug, &opts, &deps)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render_bump_text(&report));
    }
    Ok(if report.stopped.is_some() { 1 } else { 0 })
}

/// Run `pipeline smoke`: validate and smoke each selected repo against the unreleased base at
/// `--base-dir`, in a throwaway worktree. Exit 1 when any repo failed.
pub fn handle_smoke_command(
    command: PipelineCommands,
    conn: &Connection,
    config: &conductor_core::config::Config,
) -> Result<i32> {
    let PipelineCommands::Smoke {
        base_dir,
        repos,
        ticket,
        keep_worktrees,
        json,
    } = command
    else {
        bail!("not a pipeline smoke command");
    };
    if ticket.is_some() && repos.len() != 1 {
        bail!("--ticket names one repo's ticket: pass exactly one --repo with it");
    }
    let base_dir = std::fs::canonicalize(&base_dir)
        .with_context(|| format!("--base-dir {}: no such directory", base_dir.display()))?;
    let base = pipeline::local_base(&base_dir)?;
    let base_dir_str = base_dir.display().to_string();
    let exe = std::env::current_exe().context("cannot find the conductor executable")?;
    let env = [(pipeline::BASE_DIR_ENV, base_dir_str.as_str())];
    let checker = |worktree: &Path, ticket: Option<&str>| run_checks(&exe, worktree, ticket, &env);
    let registered = conductor_core::repo::RepoManager::new(conn, config).list()?;
    let selected = pipeline::select_smoke_repos(&registered, &repos)?;
    let wt_name = pipeline::smoke_worktree_name(&base.commit, &base.version);

    let mut report = pipeline::SmokeReport {
        base_dir: base_dir_str.clone(),
        base_version: base.version.clone(),
        base_commit: base.commit.clone(),
        repos: Vec::new(),
    };
    for repo in selected {
        if !json {
            eprintln!("smoking {} against the unreleased base…", repo.slug);
        }
        report.repos.push(pipeline::smoke_one_repo(
            conn,
            config,
            repo,
            &wt_name,
            ticket.as_deref(),
            keep_worktrees,
            &checker,
        ));
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render_smoke_text(&report));
    }
    Ok(report.exit_code())
}

/// The text report of `pipeline smoke`.
pub fn render_smoke_text(r: &pipeline::SmokeReport) -> String {
    let commit: String = r.base_commit.chars().take(12).collect();
    let mut out = format!(
        "Unreleased pipeline base {} ({commit}) from {}\n",
        r.base_version, r.base_dir
    );
    if r.repos.is_empty() {
        out.push_str("\nNo registered repo to smoke.\n");
    }
    for repo in &r.repos {
        out.push('\n');
        if let Some(reason) = &repo.skipped_reason {
            out.push_str(&format!("{}: skipped ({reason})\n", repo.repo));
            continue;
        }
        let pin = repo
            .pin
            .as_deref()
            .map(|p| format!(" (pins {p})"))
            .unwrap_or_default();
        out.push_str(&format!(
            "{}{pin}: {}\n",
            repo.repo,
            if repo.failed() { "FAILED" } else { "passed" }
        ));
        if let Some(e) = &repo.error {
            out.push_str(&format!("  error: {e}\n"));
        }
        if let Some(v) = &repo.validate {
            out.push_str(&format!(
                "  validate --all: {} ({})\n",
                if v.passed { "passed" } else { "FAILED" },
                v.detail
            ));
        }
        if let Some(t) = repo.smoke_ticket.as_ref().filter(|t| !t.given) {
            out.push_str(&format!(
                "  smokes used ticket {} ({}), the repo's most recent known ticket\n",
                t.label(),
                t.title
            ));
        }
        for s in &repo.smokes {
            out.push_str(&format!("  {}", smoke_line(s)));
        }
        if let Some(wt) = &repo.worktree {
            out.push_str(&format!("  worktree kept: {wt}\n"));
        }
        for w in &repo.warnings {
            out.push_str(&format!("  warning: {w}\n"));
        }
    }
    let smoked = r
        .repos
        .iter()
        .filter(|x| x.skipped_reason.is_none())
        .count();
    let failed = r.repos.iter().filter(|x| x.failed()).count();
    out.push_str(&format!(
        "\n{smoked} repo(s) smoked, {failed} failed, {} skipped\n",
        r.repos.len() - smoked
    ));
    out
}

/// The slug of the registered repo whose checkout or worktree holds the current directory.
fn registered_repo_of_cwd(
    conn: &Connection,
    config: &conductor_core::config::Config,
) -> Result<String> {
    let top = git_toplevel(&std::env::current_dir()?)?;
    let top = std::fs::canonicalize(&top).unwrap_or(top);
    let repos = conductor_core::repo::RepoManager::new(conn, config).list()?;
    repos
        .into_iter()
        .find(|r| {
            let local = Path::new(&r.local_path);
            std::fs::canonicalize(local).unwrap_or_else(|_| local.to_path_buf()) == top
        })
        .map(|r| r.slug)
        .with_context(|| {
            format!(
                "{} is not a registered repo's checkout; pass --repo <slug>",
                top.display()
            )
        })
}

const SMOKE_TIMEOUT_TAIL_LINES: usize = 8;

/// The last few lines of `text`, joined with `" | "`.
fn tail_of(text: &str) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let start = lines.len().saturating_sub(SMOKE_TIMEOUT_TAIL_LINES);
    lines[start..].join(" | ")
}

/// Run `workflow validate --all` and the dry-run smokes against `worktree` as subprocesses
/// of this binary: `validate` prints directly and exits the process, so its behaviour (layer
/// resolution, branch databases, JSON) stays exactly the existing command's. The smokes are
/// skipped when the static validation failed. `smoke_ticket`, when set, goes to every smoke
/// as `--input ticket_id=<id>`; a workflow without that input ignores it.
///
/// `env` is set on every subprocess (`pipeline smoke` passes `CONDUCTOR_PIPELINE_BASE_DIR`).
fn run_checks(
    exe: &Path,
    worktree: &Path,
    smoke_ticket: Option<&str>,
    env: &[(&str, &str)],
) -> conductor_core::error::Result<pipeline::CheckResults> {
    let wt = worktree.display().to_string();
    let spawn = |args: &[&str]| -> conductor_core::error::Result<std::process::Output> {
        std::process::Command::new(exe)
            .args(args)
            .args(["--path", &wt])
            .envs(env.iter().copied())
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| {
                conductor_core::error::ConductorError::InvalidInput(format!(
                    "failed to run `{} {} --path {wt}`: {e}",
                    exe.display(),
                    args.join(" ")
                ))
            })
    };
    let out = spawn(&["workflow", "validate", "--all"])?;
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let detail = text
        .lines()
        .rev()
        .find(|l| l.contains("workflow(s) passed"))
        .map(|l| l.trim().to_string())
        .unwrap_or_else(|| tail_of(&format!("{text}\n{}", String::from_utf8_lossy(&out.stderr))));
    let validate = pipeline::ValidateOutcome {
        passed: out.status.success(),
        detail,
    };
    let mut smokes = Vec::new();
    if validate.passed {
        for name in pipeline::SMOKE_WORKFLOWS {
            let ticket_input = smoke_ticket.map(|id| format!("ticket_id={id}"));
            let mut args = vec!["workflow", "validate", name, "--dry-run", "--json"];
            if let Some(input) = &ticket_input {
                args.extend(["--input", input.as_str()]);
            }
            let out = spawn(&args)?;
            smokes.push(parse_smoke_output(
                name,
                &String::from_utf8_lossy(&out.stdout),
                &String::from_utf8_lossy(&out.stderr),
                out.status.success(),
            ));
        }
    }
    Ok(pipeline::CheckResults { validate, smokes })
}

/// A smoke's result from the JSON object `workflow validate --dry-run --json` prints (the
/// last line that parses as one). Output with no such object, such as a crash, is a failure.
pub fn parse_smoke_output(
    name: &str,
    stdout: &str,
    stderr: &str,
    success: bool,
) -> pipeline::SmokeOutcome {
    let parsed = stdout
        .lines()
        .rev()
        .filter(|l| l.trim_start().starts_with('{'))
        .find_map(|l| serde_json::from_str::<pipeline::SmokeOutcome>(l).ok());
    match parsed {
        Some(mut outcome) => {
            // The object is the result; a nonzero exit with a pass object can't happen, but
            // never report a pass for a command that failed.
            if !success && outcome.status == pipeline::CheckStatus::Pass {
                outcome.status = pipeline::CheckStatus::Fail;
                outcome.error = Some("the command exited with an error".into());
            }
            // `validate <name> --dry-run` reports a required input with no value (ticket-to-pr's
            // ticket_id when the bump has no --ticket) as a failure; only `--all` makes it a
            // skip. For a bump it is a skip: the workflow can't start, which says nothing about
            // the new base.
            if outcome.status == pipeline::CheckStatus::Fail && !outcome.missing_inputs.is_empty() {
                outcome.status = pipeline::CheckStatus::Skip;
            }
            outcome
        }
        None => pipeline::SmokeOutcome {
            workflow: name.to_string(),
            status: pipeline::CheckStatus::Fail,
            run_id: None,
            error: Some(format!(
                "no smoke result in the output: {}",
                tail_of(&format!("{stdout}\n{stderr}"))
            )),
            missing_inputs: Vec::new(),
            warnings: Vec::new(),
            note: None,
        },
    }
}

pub fn render_bump_text(r: &pipeline::BumpReport) -> String {
    let from = r.from.as_deref().unwrap_or("no pin");
    let mut out = format!(
        "{}: pipeline base {from} -> {} (from {})\n",
        r.repo, r.to, r.base_branch
    );
    out.push_str(&format!(
        "\nDeleted ({}){}:\n",
        r.plan.deleted.len(),
        if r.plan.deleted.is_empty() {
            ""
        } else {
            " (identical to the new base)"
        }
    ));
    for f in &r.plan.deleted {
        out.push_str(&format!("  {f}\n"));
    }
    if !r.plan.deleted_stale.is_empty() {
        out.push_str(&format!(
            "\nDeleted: unchanged copies of {} ({}):\n",
            r.from.as_deref().unwrap_or("the old base"),
            r.plan.deleted_stale.len()
        ));
        for f in &r.plan.deleted_stale {
            out.push_str(&format!("  {f}\n"));
        }
        out.push_str("  restore one if something outside conductor (e.g. CI) runs it directly\n");
    }
    if !r.github_mentions.is_empty() {
        out.push_str(
            "\nWarning: deleted files named under .github/ (conductor's checks don't cover these):\n",
        );
        for m in &r.github_mentions {
            out.push_str(&format!("  {}:{}: {}\n", m.file, m.line, m.text));
        }
    }
    if !r.github_scan_errors.is_empty() {
        out.push_str(
            "\nWarning: .github/ not fully scanned; a reference in these paths isn't listed above:\n",
        );
        for e in &r.github_scan_errors {
            out.push_str(&format!("  {e}\n"));
        }
    }
    out.push_str(&format!(
        "\nOverrides kept ({}) (judge by hand):\n",
        r.plan.kept.len()
    ));
    for k in &r.plan.kept {
        let size = k.file.size_label();
        let changed = if k.file.base_changed {
            format!("  (base changed since {from})")
        } else {
            String::new()
        };
        let stale = if k.stale_copy_of_from {
            "  (kept with --keep-stale: unchanged copy of the old base)"
        } else {
            ""
        };
        out.push_str(&format!(
            "  {}  {size}{changed}{stale}\n",
            k.file.path_label()
        ));
        if k.file.base_changed {
            out.push_str(&indented_base_diff(&k.file));
        }
    }
    if let Some(e) = &r.old_base_error {
        out.push_str(&format!(
            "\nCould not fetch the old base ({e}): unchanged copies of it can't be identified, so any are kept among the overrides above, and overrides whose base copy changed since the old pin can't be marked.\n"
        ));
    }
    out.push_str(&format!(
        "\n{} repo-only file(s) untouched\n",
        r.plan.repo_only_count
    ));
    if let Some(v) = &r.validate {
        out.push_str(&format!(
            "\nvalidate --all: {} ({})\n",
            if v.passed { "passed" } else { "FAILED" },
            v.detail
        ));
    }
    if let Some(t) = r.smoke_ticket.as_ref().filter(|t| !t.given) {
        out.push_str(&format!(
            "\nsmokes used ticket {} ({}), the repo's most recent known ticket\n",
            t.label(),
            t.title
        ));
    }
    for s in &r.smokes {
        out.push_str(&smoke_line(s));
    }
    if r.dry_run {
        out.push_str("\n--dry-run: nothing written, no worktree, no checks, no PR.\n");
    }
    if let Some(reason) = &r.stopped {
        out.push_str(&format!("\nStopped before the PR: {reason}\n"));
        if let Some(wt) = &r.worktree_path {
            out.push_str(&format!(
                "Nothing was committed or pushed. The changes are in {wt}; fix them there and \
                 re-run the command.\n"
            ));
        }
    }
    if let Some(url) = &r.pr_url {
        out.push_str(&format!("\nPR: {url}\n"));
    }
    out
}

/// One smoke's line: `smoke <workflow>: <status>[, run <id> | , needs … | , <error>]`.
fn smoke_line(s: &pipeline::SmokeOutcome) -> String {
    let status = match s.status {
        pipeline::CheckStatus::Pass => "pass",
        pipeline::CheckStatus::Fail => "FAIL",
        pipeline::CheckStatus::Skip => "skip",
    };
    let detail = match (&s.run_id, &s.error, s.missing_inputs.is_empty()) {
        (Some(id), _, _) => format!(", run {id}"),
        (None, _, false) => match &s.note {
            Some(note) => format!(", needs {} ({note})", s.missing_inputs.join(", ")),
            None => format!(", needs {}", s.missing_inputs.join(", ")),
        },
        (None, Some(e), true) => format!(", {e}"),
        _ => String::new(),
    };
    format!("smoke {}: {status}{detail}\n", s.workflow)
}

/// Open the conductor database read-only; a failure warns and yields `None`, so a repo path
/// or the current directory still works without it.
fn open_db_or_warn() -> Option<Connection> {
    let db_path = conductor_core::config::db_path();
    match conductor_core::db::open_database_read_only(&db_path) {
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

/// Run `pipeline review-acceptance`: print whether a person accepted the review's findings.
fn handle_review_acceptance(
    gate_run: Option<&str>,
    for_run: Option<&str>,
    pr: Option<u64>,
    head: Option<&str>,
) -> Result<i32> {
    let lookup = match open_db_read_only()? {
        Some(conn) => find_acceptance(&conn, gate_run, for_run, pr, head)?,
        None => not_accepted("there is no conductor database"),
    };
    println!("{}", acceptance_json(&lookup)?);
    Ok(0)
}

/// Run `pipeline review-acceptance --withheld-review`: print whether a person signed off the PR's
/// withheld review at an earlier prepare-merge run's merge gate (#4649). An answer that can't be
/// read is an error: stderr and exit 1, nothing on stdout.
fn handle_withheld_review(for_run: &str, pr: u64) -> Result<i32> {
    let lookup = match open_db_read_only()? {
        Some(conn) => match review_acceptance::repo_of_run(&conn, for_run)? {
            Some(repo_id) => {
                review_acceptance::withheld_sign_off_for_pr(&conn, &repo_id, for_run, pr)?
            }
            None => WithheldLookup::no("the run that asks is not in the database or has no repo"),
        },
        None => WithheldLookup::no("there is no conductor database"),
    };
    let json = match &lookup {
        WithheldLookup::SignedOff(sign_off) => answer_json(Some(sign_off.as_ref()), "")?,
        WithheldLookup::NotSignedOff { reason } => answer_json(None::<&()>, reason)?,
    };
    println!("{json}");
    Ok(0)
}

/// One line of JSON shared by both lookups: `accepted`, `reason` and, for an answer that stands,
/// its fields.
fn answer_json<T: serde::Serialize>(accepted: Option<&T>, reason: &str) -> Result<String> {
    let value = match accepted {
        Some(answer) => {
            let mut value = serde_json::to_value(answer)?;
            value["accepted"] = true.into();
            value["reason"] = "".into();
            value
        }
        None => serde_json::json!({ "accepted": false, "reason": reason }),
    };
    Ok(value.to_string())
}

/// Open the conductor database read-only; `None` when there is none.
fn open_db_read_only() -> Result<Option<Connection>> {
    let db_path = conductor_core::config::db_path();
    conductor_core::db::open_database_read_only(&db_path)
        .with_context(|| format!("cannot read the database at {}", db_path.display()))
}

/// `pipeline accepted-tests --gate-run`: what the run's approved gate accepts.
fn gate_accepted_tests(history: &pipeline::TestHistory, run_id: &str) -> Result<String> {
    let Some(conn) = open_db_read_only()? else {
        bail!("there is no conductor database");
    };
    let acceptance = match review_acceptance::gate_acceptance_in_run(&conn, run_id)? {
        AcceptanceLookup::Accepted(acceptance) => acceptance,
        AcceptanceLookup::NotAccepted { reason, .. } => bail!("{reason}"),
    };
    let shown: Vec<_> = acceptance
        .sign_offs
        .iter()
        .map(|f| pipeline::AboutTest {
            file: &f.file,
            line: f.line,
            message: &f.message,
        })
        .collect();
    let by = pipeline::AcceptedBy {
        who: &acceptance.accepted_by,
        at: &acceptance.accepted_at,
        via: acceptance.via,
        url: None,
    };
    let new = history
        .gate_covers(&acceptance.head_sha, &shown, &by)
        .map_err(anyhow::Error::msg)?;
    let recorded = recorded_tests(&conn, run_id, acceptance.pr_number)?;
    let state = accepted_tests_json(history, &acceptance.head_sha, recorded, new, Vec::new())?;
    Ok(state.to_string())
}

/// `pipeline accepted-tests --for-run`: the state at `head`, with this round's replies and the
/// accepted findings that hold there (#4520).
fn pr_accepted_tests(
    history: &pipeline::TestHistory,
    repo: &Path,
    run_id: &str,
    pr: u64,
    head: &str,
) -> Result<String> {
    let (recorded, findings) = match open_db_read_only()? {
        Some(conn) => (
            recorded_tests(&conn, run_id, pr)?,
            recorded_findings(&conn, run_id, pr)?,
        ),
        None => (Vec::new(), Vec::new()),
    };
    // $PRIOR_CONTEXTS, or the file $PRIOR_CONTEXTS_FILE names when it is too large (#4413).
    let prior = pipeline::env_value("PRIOR_CONTEXTS").map_err(anyhow::Error::msg)?;
    let mut warnings = Vec::new();
    let mut new = Vec::new();
    if !prior.trim().is_empty() {
        let covered = pipeline::sign_off_replies(&prior).and_then(|r| history.replies_cover(&r));
        match covered {
            Ok(tests) => new = tests,
            Err(e) => warnings.push(format!("the replies on the PR accept no test: {e}")),
        }
    }
    let findings = pipeline::accepted_findings_at(repo, head, &findings);
    warnings.extend(findings.warnings);
    let mut state = accepted_tests_json(history, head, recorded, new, warnings)?;
    state["accepted_findings"] = serde_json::to_value(&findings.held)?;
    Ok(state.to_string())
}

/// The acceptances recorded for a PR of the run's repo.
fn recorded_tests(conn: &Connection, run_id: &str, pr: u64) -> Result<Vec<pipeline::AcceptedTest>> {
    match review_acceptance::repo_of_run(conn, run_id)? {
        Some(repo_id) => Ok(review_acceptance::accepted_tests_for_pr(
            conn, &repo_id, pr,
        )?),
        None => Ok(Vec::new()),
    }
}

/// The findings accepted on a PR of the run's repo, whether or not they still hold.
fn recorded_findings(
    conn: &Connection,
    run_id: &str,
    pr: u64,
) -> Result<Vec<review_acceptance::FindingAcceptance>> {
    match review_acceptance::repo_of_run(conn, run_id)? {
        Some(repo_id) => Ok(review_acceptance::accepted_findings_for_pr(
            conn, &repo_id, pr,
        )?),
        None => Ok(Vec::new()),
    }
}

/// The state at `head`, plus `new_acceptances`.
fn accepted_tests_json(
    history: &pipeline::TestHistory,
    head: &str,
    mut records: Vec<pipeline::AcceptedTest>,
    new: Vec<pipeline::AcceptedTest>,
    warnings: Vec<String>,
) -> Result<serde_json::Value> {
    records.extend(new.iter().cloned());
    let mut state = history
        .state_at(head, &records)
        .map_err(anyhow::Error::msg)?;
    state.warnings.extend(warnings);
    let mut value = serde_json::to_value(&state)?;
    value["new_acceptances"] = serde_json::to_value(&new)?;
    Ok(value)
}

fn not_accepted(reason: &str) -> AcceptanceLookup {
    AcceptanceLookup::NotAccepted {
        reason: reason.to_string(),
        approved: false,
    }
}

fn find_acceptance(
    conn: &Connection,
    gate_run: Option<&str>,
    for_run: Option<&str>,
    pr: Option<u64>,
    head: Option<&str>,
) -> Result<AcceptanceLookup> {
    if let Some(run_id) = gate_run {
        return Ok(review_acceptance::acceptance_in_run(conn, run_id)?);
    }
    let (Some(run_id), Some(pr), Some(head)) = (for_run, pr, head) else {
        bail!("pass --gate-run, or --for-run with --pr and --head");
    };
    let Some(run) = conductor_core::workflow::get_workflow_run(conn, run_id)? else {
        return Ok(not_accepted("the run that asks is not in the database"));
    };
    let Some(repo_id) = run.repo_id.as_deref() else {
        return Ok(not_accepted("the run that asks has no registered repo"));
    };
    Ok(review_acceptance::acceptance_for_pr(
        conn, repo_id, pr, head,
    )?)
}

/// One line of JSON: `accepted`, `reason` and, for an acceptance, its fields.
fn acceptance_json(lookup: &AcceptanceLookup) -> Result<String> {
    match lookup {
        AcceptanceLookup::Accepted(acceptance) => answer_json(Some(acceptance), ""),
        AcceptanceLookup::NotAccepted { reason, .. } => answer_json(None::<&()>, reason),
    }
}

pub fn handle_drift(
    conn: Option<&Connection>,
    config: &conductor_core::config::Config,
    repo: Option<String>,
    base: Option<String>,
    since: Option<String>,
    json: bool,
) -> Result<i32> {
    let repo_root = resolve_repo_root(conn, config, &repo)?;
    let report =
        pipeline::drift_for_repo(conn, config, &repo_root, base.as_deref(), since.as_deref())?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render_drift_text(&report));
    }
    Ok(exit_code(&report))
}

fn resolve_repo_root(
    conn: Option<&Connection>,
    config: &conductor_core::config::Config,
    repo: &Option<String>,
) -> Result<PathBuf> {
    Ok(match repo {
        Some(slug) => {
            let Some(conn) = conn else {
                bail!("--repo needs the conductor database, which is not available");
            };
            let r = conductor_core::repo::RepoManager::new(conn, config).get_by_slug(slug)?;
            PathBuf::from(r.local_path)
        }
        None => git_toplevel(&std::env::current_dir()?)?,
    })
}

/// Print a repo's `.conductor/verify.toml` (#3705): `--file` as given, else
/// `<repo>/.conductor/verify.toml`, else `.conductor/verify.toml` under the current
/// directory. Needs no database and no config. Exit 0, or 1 with the config error on stderr.
/// A setting that parses but can't do all it says is a `WARNING:` line on stderr (#4115).
/// `after_review = "quick"` in a repo whose CI can't run the tests instead is an error (#4367).
/// A name in `pipeline.toml`'s `[agents] can_push` without an agent file is a `WARNING:` too
/// (#4786): the agent it was meant for can't push.
pub fn handle_verify_config(
    repo: Option<&Path>,
    file: Option<&Path>,
    format: VerifyConfigFormat,
) -> Result<i32> {
    let path = match (file, repo) {
        (Some(file), _) => file.to_path_buf(),
        (None, Some(repo)) => repo.join(pipeline::VERIFY_CONFIG_PATH),
        (None, None) => PathBuf::from(pipeline::VERIFY_CONFIG_PATH),
    };
    let config = match pipeline::load_verify_config(&path, &path.to_string_lossy()) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("{e}");
            return Ok(1);
        }
    };
    if let Some(problem) = pipeline::after_review_problem(&pipeline::repo_root_of(&path), &config) {
        eprintln!("{problem}");
        return Ok(1);
    }
    for w in config.warnings(&path.to_string_lossy()) {
        eprintln!("WARNING: {w}");
    }
    warn_unknown_can_push(&pipeline::repo_root_of(&path));
    match format {
        VerifyConfigFormat::Sh => print!("{}", config.to_shell()),
        VerifyConfigFormat::Json => println!("{}", serde_json::to_string_pretty(&config)?),
    }
    Ok(0)
}

/// Warn about each name in `[agents] can_push` of the repo at `root` that no agent file has.
fn warn_unknown_can_push(root: &Path) {
    match pipeline::unknown_can_push(root) {
        Ok(names) => {
            for name in names {
                eprintln!(
                    "WARNING: {}: [agents] can_push names '{name}', which has no agent file",
                    pipeline::pin_path(root).display()
                );
            }
        }
        Err(e) => eprintln!("WARNING: cannot check [agents] can_push: {e}"),
    }
}

/// The changed paths in `file`, one per line (`-`: stdin), for a `--paths` option.
fn read_paths(file: &Path) -> Result<Vec<String>> {
    let text = if file == Path::new("-") {
        let mut s = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)
            .context("could not read the paths from stdin")?;
        s
    } else {
        std::fs::read_to_string(file)
            .with_context(|| format!("could not read {}", file.display()))?
    };
    Ok(text.lines().map(str::to_string).collect())
}

/// Print which of the changed `paths` match `globs`, or each `[[review.reviewers]]` entry of
/// `repo`'s pipeline.toml with the paths that trigger it (#3899). Needs no database and no
/// config. Exit 0 whether or not anything matched, or 1 with the error on stderr.
pub fn handle_changed(
    paths: &Path,
    globs: &[String],
    reviewers: bool,
    repo: Option<&Path>,
    format: ChangedFormat,
) -> Result<i32> {
    let ChangedFormat::Json = format;
    let json = if reviewers {
        let root = repo.unwrap_or(Path::new("."));
        let declared = match pipeline::read_declared_reviewers(root, root) {
            Ok(declared) => declared,
            Err(e) => {
                eprintln!("{e}");
                return Ok(1);
            }
        };
        serde_json::to_string(&pipeline::changed_reviewers(&declared, &read_paths(paths)?))?
    } else {
        for glob in globs {
            if let Err(e) = pipeline::check_path_glob(glob) {
                eprintln!("`--glob` {e}");
                return Ok(1);
            }
        }
        serde_json::to_string(&pipeline::changed_globs(globs, &read_paths(paths)?))?
    };
    println!("{json}");
    Ok(0)
}

/// Print which checks verify.sh runs (#3706). The config is `--file`, else
/// `<repo>/.conductor/verify.toml`; the changed files come from `--paths` (a file, or `-` for
/// stdin), else from git against `--base`, `$FEATURE_BASE_BRANCH` or `main`. Needs no
/// database and no config. Exit 0, or 1 with a config or crate error on stderr; a failed
/// diff is exit 0 with `unknown_diff`.
pub fn handle_verify_plan(
    repo: Option<&Path>,
    file: Option<&Path>,
    base: Option<String>,
    paths: Option<&Path>,
    smokes_only: bool,
    format: VerifyPlanFormat,
) -> Result<i32> {
    let VerifyPlanFormat::Json = format;
    let root = repo.unwrap_or(Path::new("."));
    let path = match file {
        Some(file) => file.to_path_buf(),
        None if repo.is_some() => root.join(pipeline::VERIFY_CONFIG_PATH),
        None => PathBuf::from(pipeline::VERIFY_CONFIG_PATH),
    };
    let config = match pipeline::load_verify_config(&path, &path.to_string_lossy()) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("{e}");
            return Ok(1);
        }
    };
    let (wf, mut warnings) = pipeline::workflow_index(root);
    let mut merge_base = None;
    let changed: Option<Vec<String>> = match paths {
        Some(p) => Some(read_paths(p)?),
        None => {
            let base = base
                .filter(|b| !b.is_empty())
                .or_else(|| std::env::var("FEATURE_BASE_BRANCH").ok())
                .filter(|b| !b.is_empty())
                .unwrap_or_else(|| "main".to_string());
            match pipeline::changed_paths(root, &base) {
                Ok((mb, list)) => {
                    merge_base = Some(mb);
                    Some(list)
                }
                Err(w) => {
                    warnings.push(w);
                    None
                }
            }
        }
    };

    if smokes_only {
        let list = changed.as_deref().unwrap_or_default();
        let (smokes, smoke_skips) = pipeline::smoke_targets(list, &config.templates, &wf);
        for w in &warnings {
            eprintln!("WARNING: {w}");
        }
        let out = pipeline::SmokePlan {
            smokes,
            smoke_skips,
        };
        println!("{}", serde_json::to_string(&out)?);
        return Ok(0);
    }

    let crates = match pipeline::resolve_crates(&config, || pipeline::run_cargo_metadata(root)) {
        Ok((crates, crate_warnings)) => {
            warnings.extend(crate_warnings);
            crates
        }
        Err(e) => {
            eprintln!("{e}");
            return Ok(1);
        }
    };
    let mut plan = pipeline::decide(changed.as_deref(), &config, &crates, &wf);
    plan.merge_base = merge_base;
    plan.warnings = warnings;
    for w in &plan.warnings {
        eprintln!("WARNING: {w}");
    }
    println!("{}", serde_json::to_string(&plan)?);
    Ok(0)
}

/// A non-empty environment value.
fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// `--repo`, else the current directory, made absolute.
fn verify_root(repo: Option<&Path>) -> PathBuf {
    let root = repo.map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    std::fs::canonicalize(&root).unwrap_or(root)
}

/// verify's config file and its name in errors: `config`, else `$VERIFY_CONFIG`, else
/// `<root>/.conductor/verify.toml`.
fn verify_config_path(root: &Path, config: Option<&Path>) -> (PathBuf, String) {
    match (config, env_non_empty("VERIFY_CONFIG")) {
        (Some(c), _) => (c.to_path_buf(), c.to_string_lossy().into_owned()),
        (None, Some(v)) => (PathBuf::from(&v), v),
        (None, None) => (
            root.join(pipeline::VERIFY_CONFIG_PATH),
            pipeline::VERIFY_CONFIG_PATH.to_string(),
        ),
    }
}

/// verify's base branch: `base`, else `$FEATURE_BASE_BRANCH`, else `main`.
fn verify_base(base: Option<String>) -> String {
    base.filter(|b| !b.is_empty())
        .or_else(|| env_non_empty("FEATURE_BASE_BRANCH"))
        .unwrap_or_else(|| "main".to_string())
}

/// The size the `compute` pool has now, without one (and with a warning) when the config can't be
/// read.
fn compute_places() -> pipeline::verify_run::ComputePlaces {
    match conductor_core::config::load_config() {
        Ok(cfg) => conductor_core::queue::pools::compute_places_now(
            &conductor_core::config::db_path(),
            &cfg,
            chrono::Utc::now(),
        ),
        Err(e) => {
            eprintln!("verify: config unreadable: {e}");
            Default::default()
        }
    }
}

/// The exit code of a verify, acceptance or quick check that a full disk stopped (#4449):
/// `EX_TEMPFAIL`. The step fails with no result, so no fix agent starts, and a resume runs it
/// again.
const DISK_FULL_EXIT: i32 = 75;

/// Say on stderr that `label`'s `command` failed on a full disk, and return [`DISK_FULL_EXIT`].
fn disk_full_exit(label: &str, command: &str) -> i32 {
    eprintln!(
        "{label}: {}",
        pipeline::verify_run::disk_full_message(command)
    );
    DISK_FULL_EXIT
}

/// Run the checks that haven't run on HEAD yet (#4364) and print the result as one line of
/// JSON. Exit 0 with a result, 1 when nothing could be decided, 75 when a check failed on a
/// full disk, 143 when a signal cancelled the run.
fn handle_acceptance_checks(opts: &pipeline::AcceptanceOptions) -> Result<i32> {
    pipeline::verify_run::exec::install_cancel_handlers();
    match pipeline::run_acceptance(opts) {
        pipeline::AcceptanceOutcome::Result(r) => {
            println!("{}", serde_json::to_string(&r)?);
            Ok(0)
        }
        pipeline::AcceptanceOutcome::Cancelled => {
            eprintln!("acceptance-checks: cancelled; the commands it started were ended");
            Ok(143)
        }
        pipeline::AcceptanceOutcome::DiskFull { command } => {
            Ok(disk_full_exit("acceptance-checks", &command))
        }
        pipeline::AcceptanceOutcome::Error(m) => {
            eprintln!("acceptance-checks: {m}");
            Ok(1)
        }
    }
}

/// Run the quick check of the change since `since` (#4367) and print the result as one line of
/// JSON. Exit 0 with a result, 1 when nothing could be decided, 143 when a signal cancelled the
/// run.
fn handle_quick_check(
    since: &str,
    base: Option<String>,
    repo: Option<&Path>,
    config: Option<&Path>,
) -> Result<i32> {
    pipeline::verify_run::exec::install_cancel_handlers();
    let root = verify_root(repo);
    let (config, config_display) = verify_config_path(&root, config);
    let opts = pipeline::VerifyOptions {
        repo: root,
        config,
        config_display,
        base: verify_base(base),
        stage: None,
        summary: false,
        defer: false,
        early: false,
        device_on_base: false,
        before_pr: false,
        compute_places: compute_places(),
        passed_suites: None,
        run_id: None,
    };
    match pipeline::run_quick(&opts, since) {
        pipeline::QuickOutcome::Result(r) => {
            println!("{}", serde_json::to_string(&r)?);
            Ok(0)
        }
        pipeline::QuickOutcome::Cancelled => {
            eprintln!("quick-check: cancelled; the commands it started were ended");
            Ok(143)
        }
        pipeline::QuickOutcome::DiskFull { command } => Ok(disk_full_exit("quick-check", &command)),
        pipeline::QuickOutcome::Error(m) => {
            eprintln!("quick-check: {m}");
            Ok(1)
        }
    }
}

/// Run verify's checks, one stage or all, or merge the kept stage results (#4114), and print
/// the result as a FLOW_OUTPUT block. The config is `--config`, else `$VERIFY_CONFIG`, else
/// `<repo>/.conductor/verify.toml`; the base is `--base`, else `$FEATURE_BASE_BRANCH`, else
/// `main`. Exit 0 with a result, 1 when `--summary` reads a result that doesn't fit the
/// schema, 2 for `--defer` or `--early` without `--stage device` or both together, or
/// `--device-on-base` with another stage, `--defer`, `--early` or `--summary`, or `--before-pr`
/// with another stage than test, `--summary`, `--defer` or `--device-on-base`, 75 when a check
/// failed on a full disk (#4449), 143 when a signal cancelled the run.
/// `--passed-suites` is checked against the run in `$CONDUCTOR_WORKFLOW_RUN_ID` (#4410).
#[allow(clippy::too_many_arguments)]
pub fn handle_verify(
    stage: Option<VerifyStageArg>,
    summary: bool,
    defer: bool,
    early: bool,
    device_on_base: bool,
    before_pr: bool,
    passed_suites: Option<String>,
    base: Option<String>,
    repo: Option<&Path>,
    config: Option<&Path>,
) -> Result<i32> {
    let stage: Option<pipeline::Stage> = stage.map(Into::into);
    if before_pr
        && (summary || defer || device_on_base || stage.is_some_and(|s| s != pipeline::Stage::Test))
    {
        eprintln!(
            "`pipeline verify --before-pr` goes only with all stages or --stage test, and not \
             with --summary, --defer or --device-on-base: it picks the script tests of \
             ticket-to-pr's first verify"
        );
        return Ok(2);
    }
    if device_on_base
        && (defer || early || summary || stage.is_some_and(|s| s != pipeline::Stage::Device))
    {
        eprintln!(
            "`pipeline verify --device-on-base` goes only with all stages or --stage device, and \
             not with --defer, --early or --summary: it leaves the device stage of a run to the \
             base branch"
        );
        return Ok(2);
    }
    if defer && stage != Some(pipeline::Stage::Device) {
        eprintln!(
            "`pipeline verify --defer` needs --stage device: only the device stage is left for \
             the end of a review"
        );
        return Ok(2);
    }
    if early && stage != Some(pipeline::Stage::Device) {
        eprintln!(
            "`pipeline verify --early` needs --stage device: only the device stage runs an \
             early check"
        );
        return Ok(2);
    }
    if early && defer {
        eprintln!(
            "`pipeline verify --early` can't go with --defer: the early check runs before the \
             PR opens, the deferral after review fixes"
        );
        return Ok(2);
    }
    pipeline::verify_run::exec::install_cancel_handlers();
    let root = verify_root(repo);
    let (config, config_display) = verify_config_path(&root, config);
    let opts = pipeline::VerifyOptions {
        repo: root,
        config,
        config_display,
        base: verify_base(base),
        stage,
        summary,
        defer,
        early,
        device_on_base,
        before_pr,
        compute_places: compute_places(),
        passed_suites,
        run_id: std::env::var(conductor_core::workflow::step_env::RUN_ID_ENV)
            .ok()
            .filter(|v| !v.is_empty()),
    };
    match pipeline::run_verify(&opts) {
        pipeline::VerifyOutcome::Result(r) => {
            print!("{}", r.flow_output());
            Ok(0)
        }
        pipeline::VerifyOutcome::Cancelled => {
            eprintln!("verify: cancelled; the commands it started were ended");
            Ok(143)
        }
        pipeline::VerifyOutcome::DiskFull { command } => Ok(disk_full_exit("verify", &command)),
        pipeline::VerifyOutcome::Misfit(m) => {
            eprintln!("{m}");
            Ok(1)
        }
    }
}

/// Whether the merge of the PR at `repo` may leave its device suites to the base branch `base`
/// (#4492), printed as one line of JSON. Exit 0 with an answer, 1 when `proof_files` can't be
/// read.
pub fn handle_device_on_base(
    base: &str,
    proof_files: Option<&Path>,
    repo: Option<&Path>,
    config: Option<&Path>,
) -> Result<i32> {
    let files: Vec<String> = match proof_files {
        None => Vec::new(),
        Some(p) => match std::fs::read_to_string(p) {
            Ok(text) => text
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect(),
            Err(e) => {
                eprintln!("device-on-base: {} can't be read: {e}", p.display());
                return Ok(1);
            }
        },
    };
    let root = verify_root(repo);
    let (config, _) = verify_config_path(&root, config);
    // prepare-merge's question (#4594); without --proof-files it is merge-prepared's answer.
    let decision = pipeline::device_on_base_decide(
        &root,
        &config,
        base,
        pipeline::DeviceOnBaseQuestion::PrepareMerge {
            proof_files: &files,
        },
    );
    println!("{}", serde_json::to_string(&decision)?);
    Ok(0)
}

/// Check a verify result on stdin against the schema, and with `record` keep it as the
/// stage's result for HEAD and print it back (#4114). Exit 0, 1 when it doesn't fit, 2 for
/// `record` without `--stage`.
pub fn handle_verify_result(
    action: VerifyResultAction,
    stage: Option<VerifyStageArg>,
    step: Option<String>,
    repo: Option<&Path>,
) -> Result<i32> {
    let root = verify_root(repo);
    let want: Option<pipeline::Stage> = stage.map(Into::into);
    let record = action == VerifyResultAction::Record;
    if record && want.is_none() {
        eprintln!("`pipeline verify-result record` needs --stage: the stage the result is for");
        return Ok(2);
    }
    let mut input = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut input)
        .context("could not read the verify result from stdin")?;
    match pipeline::verify_run::record_result(&root, &input, want, step.as_deref(), record) {
        Ok(warnings) => {
            for w in warnings {
                eprintln!("WARNING: {w}");
            }
            if record {
                print!("{input}");
            }
            Ok(0)
        }
        Err(m) => {
            eprintln!("{m}");
            Ok(1)
        }
    }
}

/// The prior_contexts text: `--input` (a file, or `-` for stdin), else $PRIOR_CONTEXTS
/// (empty when unset), or the file $PRIOR_CONTEXTS_FILE names when that is set (#4413).
fn read_prior_contexts(input: Option<&Path>) -> Result<String> {
    match input {
        Some(p) if p == Path::new("-") => {
            let mut s = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)
                .context("could not read the prior contexts from stdin")?;
            Ok(s)
        }
        Some(p) => {
            std::fs::read_to_string(p).with_context(|| format!("could not read {}", p.display()))
        }
        None => pipeline::env_value("PRIOR_CONTEXTS").map_err(anyhow::Error::msg),
    }
}

/// Print the review aggregate (#3707). Exit 0, or 1 with the fail-closed aggregate and the
/// reason on stderr. Needs no database and no config; reads files at git HEAD in the current
/// directory for the quote check (#3866).
pub fn handle_review_state(
    input: Option<&Path>,
    warnings_block: bool,
    format: ReviewStateFormat,
) -> Result<i32> {
    let ReviewStateFormat::Json = format;
    let prior = read_prior_contexts(input)?;
    match pipeline::review_state_json(&prior, warnings_block, &pipeline::GitHead::new()) {
        Ok(out) => {
            println!("{out}");
            Ok(0)
        }
        Err(failure) => {
            eprintln!("ERROR: {}", failure.message);
            println!("{}", failure.json);
            Ok(1)
        }
    }
}

/// Print the PR's conductor reviews, read from what `gh` returned on stdin (#4125). Exit 1, with
/// the reason on stderr, when that can't be read.
pub fn handle_posted_reviews(delivery: ReviewDeliveryArg, trusted_bots: &str) -> Result<i32> {
    let bots: Vec<String> = trusted_bots
        .split(',')
        .map(str::trim)
        .filter(|login| !login.is_empty())
        .map(str::to_string)
        .collect();
    match pipeline::read_posted_reviews(delivery.into(), &bots, &read_stdin()?) {
        Ok(reviews) => {
            println!("{}", reviews.to_json());
            Ok(0)
        }
        Err(e) => {
            eprintln!("{e}");
            Ok(1)
        }
    }
}

/// Everything on stdin, with invalid UTF-8 replaced.
fn read_stdin() -> Result<String> {
    let mut input = Vec::new();
    std::io::Read::read_to_end(&mut std::io::stdin(), &mut input)
        .context("could not read stdin")?;
    Ok(String::from_utf8_lossy(&input).into_owned())
}

/// Print what `submit-review` posts (#4729), built from the JSON on stdin and git's history in the
/// current directory. Exit 1, with the reason on stderr, when the input can't be read.
fn handle_review_body() -> Result<i32> {
    let history = pipeline::GitPrHistory {
        repo: Path::new("."),
    };
    let answer = pipeline::ReviewBodyInput::parse(&read_stdin()?)
        .and_then(|input| pipeline::build_review(&input, &history));
    match answer {
        Ok(answer) => {
            for note in &answer.notes {
                eprintln!("{note}");
            }
            println!("{}", answer.to_json());
            Ok(0)
        }
        Err(e) => {
            eprintln!("{e}");
            Ok(1)
        }
    }
}

/// Check `submit-review`'s output on stdin (#4729). Exit 1, with what doesn't fit on stderr.
fn handle_review_result() -> Result<i32> {
    match pipeline::check_review_result(&read_stdin()?, Path::new(".")) {
        Ok(()) => Ok(0),
        Err(e) => {
            eprintln!("{e}");
            Ok(1)
        }
    }
}

/// Print what the next review covers (#4125), with git's history in the current directory. Exit
/// 1, with the reason on stderr, when a file or the history can't be read.
pub fn handle_review_scope(
    request: &pipeline::ScopeRequest,
    reviews: Option<&Path>,
    acceptance: Option<&Path>,
) -> Result<i32> {
    let reviews: Option<pipeline::PostedReviews> = reviews.map(read_json_file).transpose()?;
    let acceptance: Option<pipeline::Acceptance> = acceptance.map(read_json_file).transpose()?;
    let history = pipeline::GitHistory {
        repo: Path::new("."),
    };
    match pipeline::decide_review_scope(request, reviews.as_ref(), acceptance.as_ref(), &history) {
        Ok(answer) => {
            if let Some(note) = &answer.note {
                eprintln!("{note}");
            }
            println!("{}", answer.to_json());
            Ok(0)
        }
        Err(e) => {
            eprintln!("{e}");
            Ok(1)
        }
    }
}

/// Print the facts about the PR checked out here (#4730). Exit 1, with the reason on stderr, when
/// the input can't be read. Anything else that can't be read is part of the answer.
pub fn handle_pr_facts(input: &Path) -> Result<i32> {
    let input: pipeline::PrFactsInput = read_json_file(input)?;
    let conn = match &input.run_id {
        Some(_) => open_db_read_only(),
        None => Ok(None),
    };
    let db = match &conn {
        Ok(Some(conn)) => pipeline::PrFactsDatabase::Open(conn),
        Ok(None) => pipeline::PrFactsDatabase::Missing,
        Err(e) => pipeline::PrFactsDatabase::Unreadable(format!("{e:#}")),
    };
    let collected = pipeline::collect_pr_facts(Path::new("."), &input, &db);
    for note in &collected.notes {
        eprintln!("Note: {note}");
    }
    println!("{}", collected.facts.to_json());
    Ok(0)
}

/// Print the merge check's decision after the floor (#4126). Exit 1, with the reason on stderr,
/// when a file can't be read. What is wrong with the rules' answer is part of the answer.
fn handle_pr_ready_check(
    facts: &Path,
    decision: &Path,
    rules: &Path,
    rules_exit: i32,
) -> Result<i32> {
    let facts: pipeline::PrFacts = read_json_file(facts)?;
    let stdout = std::fs::read(decision)
        .with_context(|| format!("could not read {}", decision.display()))?;
    // The same folder can have two names, as /tmp does on macOS.
    let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let base_scripts = std::env::var_os("CONDUCTOR_PIPELINE_BASE")
        .filter(|base| !base.is_empty())
        .map(|base| real(&Path::new(&base).join("scripts")));
    let checked = pipeline::check_pr_ready(
        &facts,
        &pipeline::PrRulesRun {
            stdout: &String::from_utf8_lossy(&stdout),
            exit: rules_exit,
            file: &real(rules),
            base_scripts: base_scripts.as_deref(),
        },
    );
    println!("{}", checked.to_json());
    Ok(0)
}

/// The JSON value in `file`.
fn read_json_file<T: serde::de::DeserializeOwned>(file: &Path) -> Result<T> {
    let text = std::fs::read_to_string(file)
        .with_context(|| format!("could not read {}", file.display()))?;
    serde_json::from_str(&text).with_context(|| format!("could not read {}", file.display()))
}

/// Print the hook caller values (#3707). Always exit 0: a value that can't be read empties
/// every value, with the reason on stderr. Needs no database and no config.
pub fn handle_hook_context(
    input: Option<&Path>,
    inputs: pipeline::HookInputs,
    format: HookContextFormat,
) -> Result<i32> {
    let HookContextFormat::Json = format;
    let prior = read_prior_contexts(input)?;
    let out = match pipeline::hook_context_json(&prior, &inputs) {
        Ok(out) => out,
        Err(e) => {
            eprintln!("hook-context: {e}; passing empty hook values");
            pipeline::review_state::to_jq_json(&pipeline::hook_context::unavailable(
                "the prior contexts could not be read",
            ))
        }
    };
    println!("{out}");
    Ok(0)
}

/// An environment value as the pipeline scripts read it: unset, or a `{{...}}` placeholder the
/// engine left literal, counts as "".
fn env_or_empty(name: &str) -> String {
    match std::env::var(name) {
        Ok(v) if !v.contains("{{") => v,
        _ => String::new(),
    }
}

/// Print the squash commit message (#3708). Exit 0, or 1 with the reason on stderr. Needs no
/// database and no config.
pub fn handle_commit_message(
    pr_json: &Path,
    pr_number: Option<String>,
    issues: Option<String>,
    format: CommitMessageFormat,
) -> Result<i32> {
    let pr_number = pr_number.unwrap_or_else(|| env_or_empty("PR_NUMBER"));
    if pr_number.is_empty() || !pr_number.bytes().all(|b| b.is_ascii_digit()) {
        eprintln!("commit-message: no valid PR number");
        return Ok(1);
    }
    let issues = match issues {
        Some(i) if i.contains("{{") => String::new(),
        Some(i) => i,
        None => env_or_empty("LINKED_ISSUES"),
    };
    let text = crate::helpers::read_input(pr_json, "the PR JSON")?;
    let pr = match pipeline::PrSnapshot::from_json(&text) {
        Ok(pr) => pr,
        Err(e) => {
            eprintln!("commit-message: {e}");
            return Ok(1);
        }
    };
    let msg = pipeline::commit_message(&pr, &pr_number, &issues);
    match format {
        CommitMessageFormat::Json => println!("{}", serde_json::to_string(&msg)?),
        CommitMessageFormat::Text => print!("Subject: {}\nBody:\n{}", msg.subject, msg.body),
    }
    Ok(0)
}

/// Print the PR description, one section of it, or a PR body with its `## Smokes` (#3708) or
/// `## Verification` (#4022) section replaced. Exit codes as pr-body.sh documents them. Needs
/// no database and no config.
pub fn handle_pr_body(
    input: Option<&Path>,
    section: Option<PrBodySectionArg>,
    replace_in: Option<&Path>,
    section_file: Option<&Path>,
    head: Option<&str>,
) -> Result<i32> {
    // `--head`, else $PR_BODY_HEAD (pr-body.sh sets it from git, #4022); empty means none.
    let env_head = std::env::var("PR_BODY_HEAD").ok();
    let head = head
        .or(env_head.as_deref())
        .map(str::trim)
        .filter(|h| !h.is_empty());
    let section = match section {
        Some(PrBodySectionArg::Full) => pipeline::PrBodySection::Full,
        Some(PrBodySectionArg::Smokes) => pipeline::PrBodySection::Smokes,
        Some(PrBodySectionArg::Decisions) => pipeline::PrBodySection::Decisions,
        Some(PrBodySectionArg::Verification) => pipeline::PrBodySection::Verification,
        Some(PrBodySectionArg::RemovedTests) => pipeline::PrBodySection::RemovedTests,
        None => pipeline::PrBodySection::from_env_value(
            &std::env::var("PR_BODY_SECTION").unwrap_or_default(),
        ),
    };

    if section == pipeline::PrBodySection::RemovedTests {
        // Nothing is built from the prior contexts: the section comes from detect-removed-tests.
        let (Some(body_file), Some(section_file)) = (replace_in, section_file) else {
            eprintln!("pr-body: --section removed-tests needs --replace-in and --section-file");
            return Ok(1);
        };
        let body = crate::helpers::read_input(body_file, "the PR body")?;
        let rendered =
            crate::helpers::read_input(section_file, "the Removed or changed tests section")?;
        print!(
            "{}",
            pipeline::replace_section(&body, pipeline::REMOVED_TESTS_HEADING, &rendered)
        );
        return Ok(0);
    }

    if let Some(body_file) = replace_in {
        let what = match section {
            pipeline::PrBodySection::Smokes => "the Smokes section",
            pipeline::PrBodySection::Verification => "the Verification section",
            _ => {
                eprintln!(
                    "pr-body: --replace-in needs --section smokes, verification or removed-tests"
                );
                return Ok(1);
            }
        };
        let body = crate::helpers::read_input(body_file, "the PR body")?;
        let rendered = match section_file {
            Some(f) => crate::helpers::read_input(f, what)?,
            None => match build_pr_body(input, section, head)? {
                Ok(text) => text.unwrap_or_default(),
                Err(code) => return Ok(code),
            },
        };
        let rendered = rendered.trim_end_matches('\n');
        if rendered.is_empty() {
            println!("{}", body.trim_end_matches('\n'));
        } else if section == pipeline::PrBodySection::Verification {
            print!(
                "{}",
                pipeline::replace_verification_section(&body, rendered)
            );
        } else {
            print!("{}", pipeline::replace_smokes_section(&body, rendered));
        }
        return Ok(0);
    }

    match build_pr_body(input, section, head)? {
        Ok(Some(text)) => println!("{text}"),
        Ok(None) => {}
        Err(code) => return Ok(code),
    }
    Ok(0)
}

/// The text for `section`, or the exit code with the reason already on stderr (none for
/// unusable prior contexts, as pr-body.sh exited 1 silently).
fn build_pr_body(
    input: Option<&Path>,
    section: pipeline::PrBodySection,
    head: Option<&str>,
) -> Result<std::result::Result<Option<String>, i32>> {
    let prior = read_prior_contexts(input)?;
    // Unset and the literal placeholder both mean the plan gate never ran; set but empty means
    // the defaults were kept.
    let feedback = std::env::var_os("PLAN_GATE_FEEDBACK")
        .map(|v| v.to_string_lossy().into_owned())
        .filter(|v| v != "{{human_review.feedback}}");
    let built = match pipeline::pr_body_at(&prior, feedback.as_deref(), section, head) {
        Ok(text) => Ok(text),
        Err(pipeline::PrBodyError::Unusable) => Err(1),
        Err(pipeline::PrBodyError::Parse(m)) => {
            eprintln!("pr-body: {m}");
            Err(1)
        }
    };
    Ok(built)
}

/// List the tests a PR removes, renames, moves or flips (#3986). Needs no database and no
/// config. Exit 0, or 1 with the git error on stderr.
pub fn handle_removed_tests(
    repo: Option<&Path>,
    base: &str,
    head: &str,
    patterns_from: Option<&str>,
    format: RemovedTestsFormat,
) -> Result<i32> {
    let root = repo.unwrap_or(Path::new("."));
    let report = match pipeline::removed_tests(root, base, head, patterns_from) {
        Ok(report) => report,
        Err(e) => {
            eprintln!("removed-tests: {e}");
            return Ok(1);
        }
    };
    let section = report.section();
    match format {
        RemovedTestsFormat::Section => {
            if !section.is_empty() {
                println!("{section}");
            }
        }
        RemovedTestsFormat::Json => {
            let mut v = serde_json::to_value(&report)?;
            v["section"] = serde_json::Value::String(section);
            println!("{}", serde_json::to_string(&v)?);
        }
    }
    Ok(0)
}

/// Fetch a pipeline base into the cache. The version is the argument, else the pin of
/// `repo_root`. Exit 0, or an error.
pub fn handle_fetch(
    repo_root: &Path,
    version: Option<String>,
    force: bool,
    json: bool,
) -> Result<i32> {
    let version = match version {
        Some(v) => v,
        None => match pipeline::read_pin(repo_root)? {
            Some(v) => v,
            None => bail!(
                "no pipeline.toml in {}; pass a version, for example `conductor pipeline fetch 0.24.0`",
                repo_root.display()
            ),
        },
    };
    let fetched = pipeline::fetch_base(
        &pipeline::base_cache_root(),
        &version,
        &pipeline::default_release_url(),
        force,
        &pipeline::http_download,
    )?;
    // The base stays cached, so it is ready once conductor is upgraded (#3704).
    if let Err(e) = pipeline::check_min_conductor(&fetched) {
        bail!(
            "{e}\nThe base is cached at {} and ready once conductor is upgraded.",
            fetched.path.display()
        );
    }
    if json {
        println!("{}", render_fetch_json(&fetched));
    } else {
        println!("{}", render_fetch_text(&fetched));
    }
    Ok(0)
}

pub fn render_fetch_text(f: &pipeline::FetchedBase) -> String {
    let what = if f.fetched {
        "fetched"
    } else {
        "already cached"
    };
    format!(
        "pipeline base {} {what} at {} (sha256 {})",
        f.version,
        f.path.display(),
        f.sha256
    )
}

pub fn render_fetch_json(f: &pipeline::FetchedBase) -> String {
    serde_json::to_string_pretty(&serde_json::json!({
        "version": f.version,
        "path": f.path.display().to_string(),
        "sha256": f.sha256,
        "commit": f.commit,
        "cached": !f.fetched,
    }))
    .expect("json value serializes")
}

/// 0 with no drift, 2 with overrides or missing files.
pub fn exit_code(report: &DriftReport) -> i32 {
    if report.has_drift() {
        2
    } else {
        0
    }
}

fn git_toplevel(dir: &Path) -> Result<PathBuf> {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .context("failed to run git")?;
    if !out.status.success() {
        bail!(
            "{} is not inside a git repo; run from a repo or pass --repo <slug>",
            dir.display()
        );
    }
    Ok(PathBuf::from(
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
    ))
}

/// A base-changed override's base diff, each line indented four spaces; `binary` without one.
fn indented_base_diff(o: &pipeline::Override) -> String {
    match &o.base_diff {
        Some(d) => d.lines().map(|l| format!("    {l}\n")).collect(),
        None => "    (binary file changed; no diff)\n".to_string(),
    }
}

pub fn render_drift_text(r: &DriftReport) -> String {
    let short = &r.base_commit[..r.base_commit.len().min(7)];
    let mut out = match r.base_source {
        pipeline::BaseSource::Pinned => format!(
            "Comparing {}/.conductor with pinned base {} ({short})\n",
            r.repo_path, r.base_ref
        ),
        _ => format!(
            "Comparing {}/.conductor with conductor-ai {} ({short}, from {})\n",
            r.repo_path,
            r.base_ref,
            r.base_source.as_str()
        ),
    };
    if let Some(since) = &r.since {
        out.push_str(&format!(
            "Overrides whose base copy changed since {since} are marked and listed first\n"
        ));
    }
    if !r.overrides.is_empty() {
        out.push_str(&format!("\nOverrides ({}):\n", r.overrides.len()));
        for o in &r.overrides {
            let changed = match (&r.since, o.base_changed) {
                (Some(since), true) => format!("  (base changed since {since})"),
                _ => String::new(),
            };
            if o.binary {
                out.push_str(&format!("  {}  (binary){changed}\n", o.path_label()));
            } else {
                out.push_str(&format!(
                    "  {}  +{} -{}{changed}\n",
                    o.path_label(),
                    o.added,
                    o.removed
                ));
            }
            if o.base_changed {
                out.push_str(&indented_base_diff(o));
            }
        }
    }
    if !r.model_overrides.is_empty() {
        out.push_str(&format!(
            "\nModel overrides ({}) (not drift; a [models] table sets the agent's model):\n",
            r.model_overrides.len()
        ));
        for m in &r.model_overrides {
            let shadows = m
                .shadows
                .as_deref()
                .map(|s| format!(", over {s} in pipeline.toml"))
                .unwrap_or_default();
            out.push_str(&format!(
                "  {} → {} ({}{shadows})\n",
                m.agent,
                m.model,
                m.source.as_str()
            ));
        }
    }
    if !r.old_setting_names.is_empty() {
        out.push_str(&format!(
            "\nOld setting names ({}) (not drift; they still work):\n",
            r.old_setting_names.len()
        ));
        for o in &r.old_setting_names {
            out.push_str(&format!("  {}: {} → {}\n", o.file, o.old, o.new));
        }
    }
    let pinned = r.base_source == pipeline::BaseSource::Pinned;
    let sections: [(&str, &Vec<String>, &str); 3] = [
        if pinned {
            (
                "From base",
                &r.missing,
                " (not copied; a run resolves them from the pinned base)",
            )
        } else {
            ("Missing", &r.missing, "")
        },
        ("Repo-only", &r.repo_only, ""),
        (
            "Unchanged copies",
            &r.unchanged,
            if pinned {
                " (identical to the base's; can be deleted, a run resolves them from the base)"
            } else {
                " (identical to the reference's)"
            },
        ),
    ];
    for (title, files, hint) in sections {
        if files.is_empty() {
            continue;
        }
        out.push_str(&format!("\n{title} ({}){hint}:\n", files.len()));
        for f in files {
            out.push_str(&format!("  {f}\n"));
        }
    }
    out.push_str(&format!(
        "\n{} unchanged, {} overrides, {} {}, {} repo-only\n",
        r.unchanged.len(),
        r.overrides.len(),
        r.missing.len(),
        if pinned { "from base" } else { "missing" },
        r.repo_only.len()
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use conductor_core::pipeline::{BaseSource, Override};

    #[test]
    fn verify_defer_is_refused_without_the_device_stage() {
        for stage in [
            None,
            Some(VerifyStageArg::Lint),
            Some(VerifyStageArg::Build),
            Some(VerifyStageArg::Test),
        ] {
            assert_eq!(
                handle_verify(stage, false, true, false, false, false, None, None, None, None)
                    .unwrap(),
                2,
                "--defer with {stage:?}"
            );
        }
    }

    #[test]
    fn verify_early_is_refused_without_the_device_stage_or_with_defer() {
        for stage in [
            None,
            Some(VerifyStageArg::Lint),
            Some(VerifyStageArg::Build),
            Some(VerifyStageArg::Test),
        ] {
            assert_eq!(
                handle_verify(stage, false, false, true, false, false, None, None, None, None)
                    .unwrap(),
                2,
                "--early with {stage:?}"
            );
        }
        assert_eq!(
            handle_verify(
                Some(VerifyStageArg::Device),
                false,
                true,
                true,
                false,
                false,
                None,
                None,
                None,
                None
            )
            .unwrap(),
            2,
            "--early with --defer"
        );
    }

    #[test]
    fn verify_before_pr_is_refused_with_another_stage_summary_defer_or_device_on_base() {
        for stage in [
            Some(VerifyStageArg::Lint),
            Some(VerifyStageArg::Build),
            Some(VerifyStageArg::Device),
        ] {
            assert_eq!(
                handle_verify(stage, false, false, false, false, true, None, None, None, None)
                    .unwrap(),
                2,
                "--before-pr with {stage:?}"
            );
        }
        for (stage, summary, defer, device_on_base) in [
            (None, true, false, false),
            (Some(VerifyStageArg::Test), false, true, false),
            (Some(VerifyStageArg::Test), false, false, true),
        ] {
            assert_eq!(
                handle_verify(
                    stage,
                    summary,
                    defer,
                    false,
                    device_on_base,
                    true,
                    None,
                    None,
                    None,
                    None
                )
                .unwrap(),
                2,
                "--before-pr with summary {summary}, defer {defer}, on base {device_on_base}"
            );
        }
    }

    #[test]
    fn verify_device_on_base_is_refused_with_another_stage_defer_early_or_summary() {
        for stage in [
            Some(VerifyStageArg::Lint),
            Some(VerifyStageArg::Build),
            Some(VerifyStageArg::Test),
        ] {
            assert_eq!(
                handle_verify(stage, false, false, false, true, false, None, None, None, None)
                    .unwrap(),
                2,
                "--device-on-base with {stage:?}"
            );
        }
        let device = Some(VerifyStageArg::Device);
        for (summary, defer, early) in [
            (false, true, false),
            (false, false, true),
            (true, false, false),
        ] {
            let stage = if summary { None } else { device };
            assert_eq!(
                handle_verify(stage, summary, defer, early, true, false, None, None, None, None)
                    .unwrap(),
                2,
                "--device-on-base with summary {summary}, defer {defer}, early {early}"
            );
        }
    }

    #[test]
    fn device_on_base_refuses_a_proof_files_list_it_cant_read() {
        let d = tempfile::tempdir().unwrap();
        let missing = d.path().join("missing.txt");
        assert_eq!(
            handle_device_on_base("main", Some(&missing), Some(d.path()), None).unwrap(),
            1
        );
    }

    fn bump_report() -> pipeline::BumpReport {
        pipeline::BumpReport {
            repo: "alpha".into(),
            from: Some("0.25.0".into()),
            to: "0.26.0".into(),
            base_branch: "main".into(),
            dry_run: false,
            worktree_path: Some("/w".into()),
            branch: Some("chore/pipeline-base-0-26-0".into()),
            plan: pipeline::bump::BumpPlan {
                deleted: vec!["scripts/a.sh".into()],
                deleted_stale: vec!["scripts/c.sh".into()],
                kept: vec![pipeline::bump::KeptOverride {
                    file: Override {
                        path: "scripts/b.sh".into(),
                        added: 3,
                        removed: 1,
                        binary: false,
                        ..Default::default()
                    },
                    stale_copy_of_from: true,
                }],
                repo_only_count: 2,
            },
            validate: Some(pipeline::ValidateOutcome {
                passed: true,
                detail: "5/5 workflow(s) passed.".into(),
            }),
            smokes: vec![
                parse_smoke_output(
                    "review-pr",
                    "{\"workflow\":\"review-pr\",\"status\":\"pass\",\"run_id\":\"R1\"}\n",
                    "",
                    true,
                ),
                parse_smoke_output(
                    "ticket-to-pr",
                    "{\"workflow\":\"ticket-to-pr\",\"status\":\"skip\",\"missing_inputs\":[\"ticket_id\"]}\n",
                    "",
                    true,
                ),
            ],
            smoke_ticket: None,
            release_notes: vec![],
            release_notes_error: None,
            old_base_error: None,
            keep_stale: true,
            github_mentions: vec![pipeline::bump::GithubMention {
                deleted: ".conductor/scripts/c.sh".into(),
                file: ".github/workflows/ci.yml".into(),
                line: 12,
                text: "run: .conductor/scripts/c.sh".into(),
            }],
            github_scan_errors: vec![],
            commit: None,
            pr_url: Some("https://github.com/o/r/pull/1".into()),
            stopped: None,
        }
    }

    #[test]
    fn smoke_output_takes_the_last_json_object() {
        let out = "SMOKE PASS review-pr\n{\"workflow\":\"review-pr\",\"status\":\"pass\",\"run_id\":\"R9\",\"stopped_at\":null,\"warnings\":[],\"info\":[],\"error\":null,\"missing_inputs\":[]}\n";
        let s = parse_smoke_output("review-pr", out, "", true);
        assert_eq!(s.status, pipeline::CheckStatus::Pass);
        assert_eq!(s.run_id.as_deref(), Some("R9"));
    }

    #[test]
    fn smoke_output_without_json_is_a_failure() {
        let s = parse_smoke_output("review-pr", "", "error: build failed\n", false);
        assert_eq!(s.status, pipeline::CheckStatus::Fail);
        assert!(s.error.unwrap().contains("build failed"));
    }

    #[test]
    fn a_pass_object_from_a_failed_command_is_a_failure() {
        let s = parse_smoke_output("x", "{\"workflow\":\"x\",\"status\":\"pass\"}\n", "", false);
        assert_eq!(s.status, pipeline::CheckStatus::Fail);
    }

    #[test]
    fn a_skip_for_missing_inputs_stays_a_skip() {
        let s = parse_smoke_output(
            "ticket-to-pr",
            "{\"workflow\":\"ticket-to-pr\",\"status\":\"skip\",\"missing_inputs\":[\"ticket_id\"]}\n",
            "",
            true,
        );
        assert_eq!(s.status, pipeline::CheckStatus::Skip);
        assert_eq!(s.missing_inputs, vec!["ticket_id"]);
    }

    #[test]
    fn a_failure_for_missing_inputs_is_a_skip() {
        // What `validate ticket-to-pr --dry-run --json` prints, exit 1, without a ticket_id.
        let s = parse_smoke_output(
            "ticket-to-pr",
            "SMOKE FAIL  ticket-to-pr  start: missing required input\n{\"workflow\":\"ticket-to-pr\",\"status\":\"fail\",\"error\":\"missing required input: ticket_id\",\"missing_inputs\":[\"ticket_id\"]}\n",
            "",
            false,
        );
        assert_eq!(s.status, pipeline::CheckStatus::Skip);
        assert_eq!(s.missing_inputs, vec!["ticket_id"]);
    }

    #[test]
    fn a_failure_without_missing_inputs_stays_a_failure() {
        let s = parse_smoke_output(
            "review-pr",
            "{\"workflow\":\"review-pr\",\"status\":\"fail\",\"error\":\"boom\"}\n",
            "",
            false,
        );
        assert_eq!(s.status, pipeline::CheckStatus::Fail);
    }

    #[test]
    fn bump_text_lists_deleted_kept_smokes_and_pr() {
        let text = render_bump_text(&bump_report());
        assert!(text.contains("pipeline base 0.25.0 -> 0.26.0"), "{text}");
        assert!(text.contains("Deleted (1)"), "{text}");
        assert!(
            text.contains("scripts/b.sh  +3 -1  (kept with --keep-stale"),
            "{text}"
        );
        assert!(
            text.contains("Deleted: unchanged copies of 0.25.0 (1):\n  scripts/c.sh\n"),
            "{text}"
        );
        assert!(
            text.contains("restore one if something outside conductor"),
            "{text}"
        );
        assert!(
            text.contains("Warning: deleted files named under .github/"),
            "{text}"
        );
        assert!(
            text.contains("  .github/workflows/ci.yml:12: run: .conductor/scripts/c.sh\n"),
            "{text}"
        );
        assert!(text.contains("smoke review-pr: pass, run R1"), "{text}");
        assert!(
            text.contains("smoke ticket-to-pr: skip, needs ticket_id"),
            "{text}"
        );
        assert!(!text.contains("smokes used ticket"), "{text}");
        assert!(text.contains("PR: https://github.com/o/r/pull/1"), "{text}");
    }

    #[test]
    fn bump_text_names_the_fallback_ticket_and_the_no_tickets_note() {
        let mut r = bump_report();
        r.smokes[1].note = Some(pipeline::NO_TICKETS_NOTE.to_string());
        let text = render_bump_text(&r);
        assert!(
            text.contains("smoke ticket-to-pr: skip, needs ticket_id (the repo has no tickets"),
            "{text}"
        );

        r.smoke_ticket = Some(pipeline::SmokeTicket {
            id: "01TICKET".into(),
            source_id: "42".into(),
            source_type: "github".into(),
            title: "Some issue".into(),
            given: false,
            same_repo_github: true,
        });
        let text = render_bump_text(&r);
        assert!(
            text.contains(
                "smokes used ticket #42 (Some issue), the repo's most recent known ticket"
            ),
            "{text}"
        );
    }

    #[test]
    fn bump_text_marks_base_changed_overrides_with_the_diff() {
        let mut r = bump_report();
        r.plan.kept.insert(
            0,
            pipeline::bump::KeptOverride {
                file: Override {
                    path: "scripts/x.sh".into(),
                    added: 1,
                    removed: 1,
                    binary: false,
                    base_changed: true,
                    base_diff: Some("@@ -1 +1 @@\n-v1\n+v2\n".into()),
                    base_path: None,
                },
                stale_copy_of_from: false,
            },
        );
        let text = render_bump_text(&r);
        assert!(
            text.contains(
                "  scripts/x.sh  +1 -1  (base changed since 0.25.0)\n    @@ -1 +1 @@\n    -v1\n    +v2\n  scripts/b.sh  +3 -1  (kept"
            ),
            "{text}"
        );
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(json["plan"]["kept"][0]["base_changed"], true);
        assert!(json["plan"]["kept"][1].get("base_changed").is_none());
    }

    #[test]
    fn bump_text_lists_github_scan_errors_only_when_there_are_some() {
        let mut r = bump_report();
        assert!(!render_bump_text(&r).contains("not fully scanned"));
        r.github_scan_errors = vec![".github/workflows: permission denied".into()];
        let text = render_bump_text(&r);
        assert!(text.contains(".github/ not fully scanned"), "{text}");
        assert!(
            text.contains(".github/workflows: permission denied"),
            "{text}"
        );
    }

    #[test]
    fn bump_text_for_a_stop_names_the_worktree() {
        let mut r = bump_report();
        r.pr_url = None;
        r.stopped = Some("the dry-run smoke of `review-pr` failed: boom".into());
        let text = render_bump_text(&r);
        assert!(text.contains("Stopped before the PR"), "{text}");
        assert!(text.contains("Nothing was committed or pushed"), "{text}");
        assert!(text.contains("/w"), "{text}");
        assert!(!text.contains("PR: http"), "{text}");
        assert!(!text.lines().any(|l| l.starts_with("PR: ")), "{text}");
    }

    #[test]
    fn bump_json_round_trips() {
        let r = bump_report();
        let json = serde_json::to_string(&r).unwrap();
        let back: pipeline::BumpReport = serde_json::from_str(&json).unwrap();
        assert_eq!(back, r);
    }

    fn smoke_report() -> pipeline::SmokeReport {
        let outcome = |workflow: &str, status| pipeline::SmokeOutcome {
            workflow: workflow.into(),
            status,
            run_id: None,
            error: None,
            missing_inputs: Vec::new(),
            warnings: Vec::new(),
            note: None,
        };
        let mut ok = pipeline::RepoSmoke::new("ios-app");
        ok.pin = Some("0.27.6".into());
        ok.validate = Some(pipeline::ValidateOutcome {
            passed: true,
            detail: "5 workflow(s) passed".into(),
        });
        ok.smokes = vec![
            outcome("review-pr", pipeline::CheckStatus::Pass),
            outcome("ticket-to-pr", pipeline::CheckStatus::Skip),
        ];
        let mut skipped = pipeline::RepoSmoke::new("notes");
        skipped.skipped_reason = Some("no pipeline base pinned on main".into());
        pipeline::SmokeReport {
            base_dir: "/tmp/base".into(),
            base_version: "0.27.7".into(),
            base_commit: "0123456789abcdef".into(),
            repos: vec![ok, skipped],
        }
    }

    #[test]
    fn smoke_text_lists_each_repo_and_a_summary() {
        let mut r = smoke_report();
        r.repos[0].smokes[0].status = pipeline::CheckStatus::Fail;
        r.repos[0].smokes[0].run_id = None;
        r.repos[0].smokes[0].error = Some("boom".into());
        let text = render_smoke_text(&r);
        assert!(
            text.starts_with("Unreleased pipeline base 0.27.7 (0123456789ab) from /tmp/base\n"),
            "{text}"
        );
        assert!(text.contains("ios-app (pins 0.27.6): FAILED"), "{text}");
        assert!(
            text.contains("  validate --all: passed (5 workflow(s) passed)"),
            "{text}"
        );
        assert!(text.contains("  smoke review-pr: FAIL, boom"), "{text}");
        assert!(text.contains("  smoke ticket-to-pr: skip"), "{text}");
        assert!(
            text.contains("notes: skipped (no pipeline base pinned on main)"),
            "{text}"
        );
        assert!(
            text.contains("1 repo(s) smoked, 1 failed, 1 skipped"),
            "{text}"
        );
    }

    fn report(overrides: Vec<Override>, missing: Vec<String>) -> DriftReport {
        let mut r = DriftReport {
            repo_path: "/r".into(),
            base_ref: "v1.0.0".into(),
            base_commit: "abcdef0123456789".into(),
            base_source: BaseSource::Cache,
            base_checksum: None,
            unchanged: vec!["scripts/a.sh".into()],
            overrides,
            missing,
            repo_only: vec!["prompts/x.md".into()],
            drift: false,
            model_overrides: vec![],
            since: None,
            old_setting_names: vec![],
        };
        r.drift = r.has_drift();
        r
    }

    #[test]
    fn exit_code_is_2_only_for_overrides_or_missing() {
        assert_eq!(exit_code(&report(vec![], vec![])), 0);
        assert_eq!(exit_code(&report(vec![], vec!["agents/a.md".into()])), 2);
        let o = Override {
            path: "workflows/t.wf".into(),
            added: 12,
            removed: 3,
            binary: false,
            ..Default::default()
        };
        assert_eq!(exit_code(&report(vec![o], vec![])), 2);
    }

    #[test]
    fn text_names_the_base_script_an_override_in_another_language_replaces() {
        let o = Override {
            path: "scripts/verify.py".into(),
            base_path: Some("scripts/verify.sh".into()),
            added: 4,
            removed: 2,
            ..Default::default()
        };
        let text = render_drift_text(&report(vec![o], vec![]));
        assert!(
            text.contains("scripts/verify.py (overrides scripts/verify.sh)  +4 -2"),
            "{text}"
        );
    }

    #[test]
    fn text_lists_each_category_and_summary() {
        let o = Override {
            path: "workflows/t.wf".into(),
            added: 12,
            removed: 3,
            binary: false,
            ..Default::default()
        };
        let text = render_drift_text(&report(vec![o], vec!["agents/a.md".into()]));
        assert!(
            text.contains("conductor-ai v1.0.0 (abcdef0, from cache)"),
            "{text}"
        );
        assert!(text.contains("workflows/t.wf  +12 -3"), "{text}");
        assert!(text.contains("Missing (1)"), "{text}");
        assert!(text.contains("Repo-only (1)"), "{text}");
        assert!(text.contains("Unchanged copies (1)"), "{text}");
        assert!(
            text.contains("1 unchanged, 1 overrides, 1 missing, 1 repo-only"),
            "{text}"
        );
    }

    #[test]
    fn text_lists_model_overrides_without_drift() {
        let mut r = report(vec![], vec![]);
        r.model_overrides = vec![
            pipeline::ModelOverride {
                agent: "implement".into(),
                model: "claude-opus-5-5".into(),
                source: pipeline::OverrideSource::PipelineToml,
                shadows: None,
            },
            pipeline::ModelOverride {
                agent: "plan".into(),
                model: "m2".into(),
                source: pipeline::OverrideSource::UserConfig,
                shadows: Some("m1".into()),
            },
        ];
        assert_eq!(exit_code(&r), 0);
        let text = render_drift_text(&r);
        assert!(text.contains("Model overrides (2)"), "{text}");
        assert!(
            text.contains("implement → claude-opus-5-5 (pipeline.toml)"),
            "{text}"
        );
        assert!(
            text.contains("plan → m2 (config.toml, over m1 in pipeline.toml)"),
            "{text}"
        );
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(json["model_overrides"][0]["source"], "pipeline.toml");
    }

    #[test]
    fn text_lists_old_setting_names_without_drift() {
        let mut r = report(vec![], vec![]);
        r.old_setting_names = vec![pipeline::OldSettingName {
            file: ".conductor/pipeline.toml".into(),
            old: "`[ci] pr_checks`".into(),
            new: "`[ci] runs_on_prs`".into(),
        }];
        assert_eq!(exit_code(&r), 0);
        assert!(!r.has_drift());
        let text = render_drift_text(&r);
        assert!(text.contains("Old setting names (1) (not drift"), "{text}");
        assert!(
            text.contains(".conductor/pipeline.toml: `[ci] pr_checks` → `[ci] runs_on_prs`"),
            "{text}"
        );
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(json["old_setting_names"][0]["new"], "`[ci] runs_on_prs`");
        // None: neither the text nor the JSON has the section.
        let r = report(vec![], vec![]);
        assert!(!render_drift_text(&r).contains("Old setting names"));
        assert!(serde_json::to_value(&r)
            .unwrap()
            .get("old_setting_names")
            .is_none());
    }

    #[test]
    fn drift_text_marks_base_changed_overrides_when_since_is_given() {
        let changed = Override {
            path: "scripts/x.sh".into(),
            added: 1,
            removed: 1,
            base_changed: true,
            base_diff: Some("@@ -1 +1 @@\n-v1\n+v2\n".into()),
            ..Default::default()
        };
        let same = Override {
            path: "scripts/y.sh".into(),
            added: 2,
            ..Default::default()
        };
        let mut r = report(vec![changed, same], vec![]);
        r.since = Some("0.25.0".into());
        let text = render_drift_text(&r);
        assert!(
            text.contains("Overrides whose base copy changed since 0.25.0 are marked"),
            "{text}"
        );
        assert!(
            text.contains(
                "  scripts/x.sh  +1 -1  (base changed since 0.25.0)\n    @@ -1 +1 @@\n    -v1\n    +v2\n  scripts/y.sh  +2 -0\n"
            ),
            "{text}"
        );
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(json["since"], "0.25.0");
        assert_eq!(json["overrides"][0]["base_changed"], true);

        // Without --since there is no header line.
        r.since = None;
        assert!(!render_drift_text(&r).contains("are marked"));
    }

    #[test]
    fn pinned_text_names_the_pinned_base() {
        let mut r = report(vec![], vec![]);
        r.base_source = BaseSource::Pinned;
        r.base_ref = "0.24.0".into();
        let text = render_drift_text(&r);
        assert!(text.contains("with pinned base 0.24.0 (abcdef0)"), "{text}");
    }

    #[test]
    fn fetch_output_says_whether_it_downloaded() {
        let mut f = pipeline::FetchedBase {
            path: "/c/0.24.0".into(),
            version: "0.24.0".into(),
            sha256: "ab".repeat(32),
            commit: "abc".into(),
            min_conductor: None,
            fetched: true,
        };
        assert!(render_fetch_text(&f).contains("0.24.0 fetched at /c/0.24.0 (sha256 abab"));
        f.fetched = false;
        assert!(render_fetch_text(&f).contains("already cached"));
        let v: serde_json::Value = serde_json::from_str(&render_fetch_json(&f)).unwrap();
        assert_eq!(v["cached"], true);
        assert_eq!(v["version"], "0.24.0");
    }
}
