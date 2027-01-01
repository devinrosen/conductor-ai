use std::collections::{HashMap, VecDeque};
use std::io::BufRead as _;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::helpers::make_resource;
use conductor_core::queue::step_pools::StepPools;
use conductor_core::waits::ResourceWait;
use conductor_core::Conductor;
use rmcp::model::Resource;

// ---------------------------------------------------------------------------
// Resource enumeration
// ---------------------------------------------------------------------------

pub(super) fn enumerate_resources(conductor: &Conductor) -> anyhow::Result<Vec<Resource>> {
    use conductor_core::repo::RepoManager;
    use conductor_core::tickets::TicketSyncer;
    use conductor_core::worktree::WorktreeManager;

    let conn = &conductor.conn;
    let config = &conductor.config;

    let mut resources = Vec::new();

    // conductor://repos — always present
    resources.push(make_resource(
        "conductor://repos",
        "repos",
        "All registered repos",
    ));

    let repo_mgr = RepoManager::new(conn, config);
    let repos = repo_mgr.list()?;

    // Bulk-fetch all tickets, worktrees, and workflow runs once to avoid N+1 queries.
    let syncer = TicketSyncer::new(conn);
    let all_tickets = syncer.list(None)?;

    let wt_mgr = WorktreeManager::new(conn, config);
    let all_worktrees = wt_mgr.list(None, false)?;

    for repo in &repos {
        resources.push(make_resource(
            format!("conductor://repo/{}", repo.slug),
            format!("repo:{}", repo.slug),
            format!("Repo details for {}", repo.slug),
        ));
        resources.push(make_resource(
            format!("conductor://tickets/{}", repo.slug),
            format!("tickets:{}", repo.slug),
            format!("Open tickets for {}", repo.slug),
        ));
        resources.push(make_resource(
            format!("conductor://worktrees/{}", repo.slug),
            format!("worktrees:{}", repo.slug),
            format!("Worktrees for {}", repo.slug),
        ));
        resources.push(make_resource(
            format!("conductor://runs/{}", repo.slug),
            format!("runs:{}", repo.slug),
            format!("Recent workflow runs for {}", repo.slug),
        ));
        resources.push(make_resource(
            format!("conductor://workflows/{}", repo.slug),
            format!("workflows:{}", repo.slug),
            format!("Available workflow definitions for {}", repo.slug),
        ));

        // Individual tickets (cap at 100 per repo, filtered from bulk fetch)
        for ticket in all_tickets
            .iter()
            .filter(|t| t.repo_id == repo.id)
            .take(100)
        {
            resources.push(make_resource(
                format!("conductor://ticket/{}/{}", repo.slug, ticket.source_id),
                format!("ticket:{}#{}", repo.slug, ticket.source_id),
                format!("#{} — {}", ticket.source_id, ticket.title),
            ));
        }

        // Individual worktrees (filtered from bulk fetch)
        for wt in all_worktrees.iter().filter(|w| w.repo_id == repo.id) {
            resources.push(make_resource(
                format!("conductor://worktree/{}/{}", repo.slug, wt.slug),
                format!("worktree:{}/{}", repo.slug, wt.slug),
                format!("Worktree {} in {}", wt.slug, repo.slug),
            ));
        }

        // Per-repo workflow runs: query directly by repo_id to avoid the global
        // cap silently dropping older runs when many repos are registered.
        let repo_runs =
            conductor_core::workflow::list_workflow_runs_by_repo_id(conn, &repo.id, 50, 0)?;
        for run in &repo_runs {
            resources.push(make_resource(
                format!("conductor://run/{}", run.id),
                format!("run:{}", run.id),
                format!("Workflow run {} ({})", run.workflow_name, run.status),
            ));
        }
    }

    Ok(resources)
}

// ---------------------------------------------------------------------------
// Resource reading
// ---------------------------------------------------------------------------

pub(super) fn read_resource_by_uri(conductor: &Conductor, uri: &str) -> anyhow::Result<String> {
    use conductor_core::repo::RepoManager;
    use conductor_core::tickets::TicketSyncer;
    use conductor_core::worktree::WorktreeManager;
    use std::collections::HashMap;

    let conn = &conductor.conn;
    let config = &conductor.config;

    if uri == "conductor://repos" {
        let mgr = RepoManager::new(conn, config);
        let repos = mgr.list()?;
        if repos.is_empty() {
            return Ok(
                "No repos registered. Use `conductor repo register` to register one.".into(),
            );
        }
        let mut out = String::new();
        for r in repos {
            out.push_str(&format!(
                "slug: {}\nlocal_path: {}\nremote_url: {}\ndefault_branch: {}\n\n",
                r.slug, r.local_path, r.remote_url, r.default_branch
            ));
        }
        return Ok(out);
    }

    if let Some(slug) = uri.strip_prefix("conductor://repo/") {
        let mgr = RepoManager::new(conn, config);
        let r = mgr.get_by_slug(slug)?;
        return Ok(format!(
            "slug: {}\nlocal_path: {}\nremote_url: {}\ndefault_branch: {}\nworkspace_dir: {}\ncreated_at: {}\n",
            r.slug, r.local_path, r.remote_url, r.default_branch, r.workspace_dir, r.created_at
        ));
    }

    if let Some(repo_slug) = uri.strip_prefix("conductor://tickets/") {
        let repo_mgr = RepoManager::new(conn, config);
        let repo = repo_mgr.get_by_slug(repo_slug)?;
        let syncer = TicketSyncer::new(conn);
        let tickets = syncer.list(Some(&repo.id))?;
        if tickets.is_empty() {
            return Ok(format!(
                "No tickets for {repo_slug}. Run `conductor tickets sync` first."
            ));
        }
        let mut out = String::new();
        for t in tickets {
            out.push_str(&format!(
                "id: {}\nsource_id: {}\ntitle: {}\nstate: {}\nlabels: {}\nurl: {}\n\n",
                t.id, t.source_id, t.title, t.state, t.labels, t.url
            ));
        }
        return Ok(out);
    }

    // conductor://ticket/{repo}/{source_id}
    if let Some(rest) = uri.strip_prefix("conductor://ticket/") {
        let parts: Vec<&str> = rest.splitn(2, '/').collect();
        if parts.len() == 2 {
            let repo_slug = parts[0];
            let source_id = parts[1];
            let repo_mgr = RepoManager::new(conn, config);
            let repo = repo_mgr.get_by_slug(repo_slug)?;
            let syncer = TicketSyncer::new(conn);
            let ticket = syncer.get_by_source_id(&repo.id, source_id)?;
            let labels = syncer.get_labels(&ticket.id)?;
            let label_str: Vec<String> = labels.iter().map(|l| l.label.clone()).collect();
            return Ok(format!(
                "source_id: {}\ntitle: {}\nstate: {}\nlabels: {}\nassignee: {}\nurl: {}\nbody:\n{}\n",
                ticket.source_id,
                ticket.title,
                ticket.state,
                label_str.join(", "),
                ticket.assignee.as_deref().unwrap_or("none"),
                ticket.url,
                ticket.body
            ));
        }
    }

    if let Some(repo_slug) = uri.strip_prefix("conductor://worktrees/") {
        let repo_mgr = RepoManager::new(conn, config);
        let repo = repo_mgr.get_by_slug(repo_slug)?;
        let wt_mgr = WorktreeManager::new(conn, config);
        let worktrees = wt_mgr.list(Some(&repo.slug), false)?;
        if worktrees.is_empty() {
            return Ok(format!("No worktrees for {repo_slug}."));
        }
        let mut out = String::new();
        for wt in worktrees {
            out.push_str(&format!(
                "slug: {}\nbranch: {}\npath: {}\nstatus: {}\ncreated_at: {}\nticket_id: {}\n\n",
                wt.slug,
                wt.branch,
                wt.path,
                wt.status,
                wt.created_at,
                wt.ticket_id.as_deref().unwrap_or("none")
            ));
        }
        return Ok(out);
    }

    // conductor://worktree/{repo}/{slug}
    if let Some(rest) = uri.strip_prefix("conductor://worktree/") {
        let parts: Vec<&str> = rest.splitn(2, '/').collect();
        if parts.len() == 2 {
            let repo_slug = parts[0];
            let wt_slug = parts[1];
            let repo_mgr = RepoManager::new(conn, config);
            let repo = repo_mgr.get_by_slug(repo_slug)?;
            let wt_mgr = WorktreeManager::new(conn, config);
            let wt = wt_mgr.get_by_slug(&repo.id, wt_slug)?;
            let mut out = format!(
                "slug: {}\nbranch: {}\npath: {}\nstatus: {}\ncreated_at: {}\n",
                wt.slug, wt.branch, wt.path, wt.status, wt.created_at
            );
            if let Some(ticket_id) = &wt.ticket_id {
                let syncer = TicketSyncer::new(conn);
                match syncer.get_by_id(ticket_id) {
                    Ok(ticket) => out.push_str(&format!(
                        "linked_ticket: #{} — {}\n",
                        ticket.source_id, ticket.title
                    )),
                    Err(e) => out.push_str(&format!(
                        "linked_ticket_error: could not load ticket {ticket_id}: {e}\n"
                    )),
                }
            }
            return Ok(out);
        }
    }

    if let Some(repo_slug) = uri.strip_prefix("conductor://runs/") {
        let repo_mgr = RepoManager::new(conn, config);
        let repo = repo_mgr.get_by_slug(repo_slug)?;
        let repo_runs =
            conductor_core::workflow::list_workflow_runs_by_repo_id(conn, &repo.id, 50, 0)?;
        if repo_runs.is_empty() {
            return Ok(format!("No workflow runs for {repo_slug}."));
        }
        // Cache worktree lookups so we don't hit the DB (and load_config) once per run.
        let wt_mgr = WorktreeManager::new(conn, config);
        let mut wt_cache: HashMap<String, (String, String)> = HashMap::new();
        let mut out = String::new();
        for run in &repo_runs {
            let (slug, branch) = if let Some(wt_id) = run.worktree_id.as_deref() {
                if let Some(cached) = wt_cache.get(wt_id) {
                    (Some(cached.0.clone()), Some(cached.1.clone()))
                } else {
                    match wt_mgr.get_by_id(wt_id) {
                        Ok(wt) => {
                            wt_cache
                                .insert(wt_id.to_string(), (wt.slug.clone(), wt.branch.clone()));
                            (Some(wt.slug), Some(wt.branch))
                        }
                        Err(_) => (None, None),
                    }
                }
            } else {
                (None, None)
            };
            out.push_str(&format_run_summary_line(
                run,
                slug.as_deref(),
                branch.as_deref(),
            ));
        }
        return Ok(out);
    }

    if let Some(run_id) = uri.strip_prefix("conductor://run/") {
        let run = conductor_core::workflow::get_workflow_run(conn, run_id)?
            .ok_or_else(|| anyhow::anyhow!("Workflow run {run_id} not found"))?;
        let steps = conductor_core::workflow::get_workflow_steps(conn, run_id)?;
        let claude_dir = config.general.resolve_optional_claude_dir();
        return Ok(format_run_detail_with_log(
            conn,
            &run,
            &steps,
            claude_dir.as_deref(),
            chrono::Utc::now(),
        ));
    }

    if let Some(repo_slug) = uri.strip_prefix("conductor://workflows/") {
        let repo_mgr = RepoManager::new(conn, config);
        let repo = repo_mgr.get_by_slug(repo_slug)?;
        let (defs, warnings) =
            conductor_core::workflow::list_defs(&repo.local_path, &repo.local_path)?;
        let mut out = String::new();
        for w in &warnings {
            out.push_str(&format!(
                "warning: Failed to parse {}: {}\n",
                w.file, w.message
            ));
        }
        if defs.is_empty() {
            out.push_str(&format!("No workflow definitions found in {repo_slug}."));
        } else {
            for def in defs {
                out.push_str(&format_workflow_def(&def));
            }
        }
        return Ok(out);
    }

    anyhow::bail!("Unknown conductor:// URI: {uri}")
}

// ---------------------------------------------------------------------------
// Workflow formatting helpers (shared between resource reader and tool handlers)
// ---------------------------------------------------------------------------

pub(crate) fn format_workflow_def(def: &conductor_core::workflow::WorkflowDef) -> String {
    let mut out = format!(
        "name: {}\ndescription: {}\ntrigger: {}\n",
        def.name, def.description, def.trigger
    );
    if !def.inputs.is_empty() {
        out.push_str("inputs:\n");
        for input in &def.inputs {
            out.push_str(&format!("  - name: {}\n", input.name));
            out.push_str(&format!("    required: {}\n", input.required));
            let type_str = match input.input_type {
                conductor_core::workflow::InputType::Boolean => "boolean",
                conductor_core::workflow::InputType::String => "string",
            };
            out.push_str(&format!("    type: {type_str}\n"));
            if let Some(ref default) = input.default {
                out.push_str(&format!("    default: {default}\n"));
            }
            if let Some(ref description) = input.description {
                out.push_str(&format!("    description: {description}\n"));
            }
        }
    }
    if !def.targets.is_empty() {
        out.push_str(&format!("targets: [{}]\n", def.targets.join(", ")));
    }
    if let Some(ref group) = def.group {
        out.push_str(&format!("group: {group}\n"));
    }
    out.push('\n');
    out
}

// ---------------------------------------------------------------------------
// Run formatting helpers (shared between resource reader and tool handlers)
// ---------------------------------------------------------------------------

/// Append the `worktree_slug:` / `worktree_branch:` lines shared by every run row.
fn push_worktree_lines(out: &mut String, slug: Option<&str>, branch: Option<&str>) {
    if let Some(slug) = slug {
        out.push_str(&format!("worktree_slug: {slug}\n"));
    }
    if let Some(branch) = branch {
        out.push_str(&format!("worktree_branch: {branch}\n"));
    }
}

pub(crate) fn format_run_summary_line(
    run: &conductor_core::workflow::WorkflowRun,
    worktree_slug: Option<&str>,
    worktree_branch: Option<&str>,
) -> String {
    let mut out = format!(
        "id: {}\nworkflow: {}\nstatus: {}\nstarted_at: {}\n",
        run.id, run.workflow_name, run.status, run.started_at
    );
    push_worktree_lines(&mut out, worktree_slug, worktree_branch);
    out.push('\n');
    out
}

pub(crate) fn format_run_summary_line_with_repo(
    run: &conductor_core::workflow::WorkflowRun,
    repo_slug: Option<&str>,
    worktree_slug: Option<&str>,
    worktree_branch: Option<&str>,
) -> String {
    format!(
        "repo: {}\n{}",
        repo_slug.unwrap_or("unknown"),
        format_run_summary_line(run, worktree_slug, worktree_branch)
    )
}

/// `outcome: stopped` and `stop_reason: <reason>` for a run that ended on purpose: a
/// `stopped` run (#3747), or a failed run with a legacy `conductor-stop:` refusal or a
/// rejected gate (#3611), whose stored `status:` stays `failed`.
fn push_stop_lines(out: &mut String, run: &conductor_core::workflow::ConductorWorkflowRun) {
    if let Some(refusal) = run.refused.as_ref() {
        out.push_str(&format!("outcome: stopped\nrefused: {}\n", refusal.reason));
    } else if let Some(reason) = run.stop_reason.as_deref() {
        out.push_str(&format!("outcome: stopped\nstop_reason: {reason}\n"));
    }
}

/// Extra `list_runs` row lines: ended_at, parent run (`child: true`), ticket and PR target.
/// Each line appears only when the run records it. `ticket_source_id` is the
/// run's ticket resolved to its source id (e.g. the GitHub issue number).
/// Whether `step` is running or waiting: a step that has a pool to report (#4189).
fn is_active_step(step: &conductor_core::workflow::WorkflowRunStep) -> bool {
    use conductor_core::workflow::WorkflowStepStatus;
    matches!(
        step.status,
        WorkflowStepStatus::Running | WorkflowStepStatus::Waiting
    )
}

/// The pool `step` is in, `none` when it is in none, or `unknown` when the pools or the lookup
/// failed (logged with the run): a failure is never reported as `none` (#4189).
fn step_pool_name(
    conn: &rusqlite::Connection,
    pools: Option<&StepPools>,
    step: &conductor_core::workflow::WorkflowRunStep,
) -> String {
    let Some(pools) = pools else {
        return "unknown".to_string();
    };
    match pools.pool_of(conn, &step.workflow_run_id, &step.step_name) {
        Ok(pool) => pool.unwrap_or_else(|| "none".to_string()),
        Err(e) => {
            tracing::warn!(run_id = %step.workflow_run_id, "step pool lookup failed: {e}");
            "unknown".to_string()
        }
    }
}

/// [`StepPools::now_if`], or `None` with the failure logged.
fn read_step_pools(conn: &rusqlite::Connection, any_active: bool) -> Option<StepPools> {
    StepPools::now_if(conn, any_active)
        .map_err(|e| tracing::warn!("reading the pools of the steps failed: {e}"))
        .ok()
}

/// The running and waiting steps of a list of runs, with the pools, read once for the list.
pub(crate) struct ActiveStepPools {
    steps: HashMap<String, Vec<conductor_core::workflow::WorkflowRunStep>>,
    /// `None` when the pools couldn't be read.
    pools: Option<StepPools>,
}

impl ActiveStepPools {
    /// Read for `runs`. A failed read is logged and shows no steps.
    pub(crate) fn read(
        conn: &rusqlite::Connection,
        runs: &[conductor_core::workflow::ConductorWorkflowRun],
    ) -> Self {
        let ids: Vec<&str> = runs.iter().map(|run| run.id.as_str()).collect();
        let steps =
            conductor_core::workflow::get_active_steps_for_runs(conn, &ids).unwrap_or_else(|e| {
                tracing::warn!("active steps for the run list failed: {e}");
                HashMap::new()
            });
        let pools = read_step_pools(conn, !steps.is_empty());
        Self { steps, pools }
    }

    /// `active_step: <name> (pool: <pool>)` for each running or waiting step of `run_id`, with
    /// `none` for a step in no pool, and `, progress: <line>` for a script that reports it (#4123).
    pub(crate) fn lines(&self, conn: &rusqlite::Connection, run_id: &str) -> String {
        let steps = self.steps.get(run_id).into_iter().flatten();
        steps
            .map(|step| {
                let pool = step_pool_name(conn, self.pools.as_ref(), step);
                let progress =
                    conductor_core::workflow::script_progress_line(step, chrono::Utc::now())
                        .map(|line| format!(", progress: {line}"))
                        .unwrap_or_default();
                // What the script says it waits for (#4616).
                let wait = conductor_core::workflow::step_script_wait_text(step)
                    .map(|text| format!(", {text}"))
                    .unwrap_or_default();
                format!(
                    "active_step: {} (pool: {pool}{progress}{wait})\n",
                    step.step_name
                )
            })
            .collect()
    }
}

pub(crate) fn format_run_extra_lines(
    run: &conductor_core::workflow::ConductorWorkflowRun,
    ticket_source_id: Option<&str>,
) -> String {
    let mut out = String::new();
    if run.dry_run {
        out.push_str("dry_run: true\n");
    }
    if run.dismissed {
        out.push_str("dismissed: true\n");
    }
    push_stop_lines(&mut out, run);
    if let Some(ended) = run.ended_at.as_deref() {
        out.push_str(&format!("ended_at: {ended}\n"));
    }
    if let Some(parent) = run.parent_workflow_run_id.as_deref() {
        out.push_str(&format!("child: true\nparent_run_id: {parent}\n"));
    }
    if let Some(ticket) = ticket_source_id {
        out.push_str(&format!("ticket: {ticket}\n"));
    }
    let pr = run
        .inputs
        .get("pr_number")
        .or_else(|| run.inputs.get("pr"))
        .filter(|v| !v.is_empty());
    if let Some(pr) = pr {
        out.push_str(&format!("pr: {pr}\n"));
    }
    if let Some(label) = run.target_label.as_deref() {
        out.push_str(&format!("target: {label}\n"));
    }
    out
}

/// The gates waiting in the run or a child run, with the run and step ID an answer needs.
fn push_waiting_gates(
    out: &mut String,
    conn: &rusqlite::Connection,
    run: &conductor_core::workflow::ConductorWorkflowRun,
) {
    let gates = conductor_core::workflow::gates_to_report(conn, run).unwrap_or_else(|e| {
        tracing::warn!("run {}: waiting gate lookup failed: {e}", run.id);
        Vec::new()
    });
    if gates.is_empty() {
        return;
    }
    out.push_str("waiting_gates:\n");
    for g in gates {
        out.push_str(&format!(
            "  - {} [{}] run_id: {} step_id: {}\n",
            g.step_name, g.gate_type, g.run_id, g.step_id
        ));
    }
}

/// The resource that holds `run`, when no person has to answer anything about it: a person
/// request wins, as in the run's `wait` on the web API.
fn resource_wait_of(
    conn: &rusqlite::Connection,
    run: &conductor_core::workflow::ConductorWorkflowRun,
) -> Option<ResourceWait> {
    match conductor_core::queue::run_wait_for(conn, run) {
        Some(conductor_core::waits::Wait::Resource(resource)) => Some(resource),
        _ => None,
    }
}

fn format_run_detail(
    conn: &rusqlite::Connection,
    run: &conductor_core::workflow::ConductorWorkflowRun,
    steps: &[conductor_core::workflow::WorkflowRunStep],
    worktree_slug: Option<&str>,
    worktree_branch: Option<&str>,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let mut out = format!(
        "id: {}\nworkflow: {}\nstatus: {}\nstarted_at: {}\nended_at: {}\nsummary: {}\n",
        run.id,
        run.workflow_name,
        run.status,
        run.started_at,
        run.ended_at.as_deref().unwrap_or("running"),
        run.result_summary.as_deref().unwrap_or("none")
    );
    if run.dry_run {
        out.push_str("dry_run: true\n");
    }
    push_stop_lines(&mut out, run);
    // What holds the run when nobody has to act (#3929). While the run waits for a place in its
    // pool, its `waiting_on` only names that pool, so it is left out.
    let resource = resource_wait_of(conn, run);
    let queue_hold = matches!(
        resource,
        Some(ResourceWait::Slot { .. } | ResourceWait::Merge { .. })
    );
    if let Some(wait) = &resource {
        out.push_str(&format!("wait: {}\n", wait.describe()));
    }
    if run.status == conductor_core::workflow::WorkflowRunStatus::Waiting && !queue_hold {
        if let Some(waiting_on) = run.waiting_on.as_ref() {
            let (line, prompt) = conductor_core::workflow::format_waiting_on(waiting_on);
            out.push_str(&format!("blocked_on: {line}\n"));
            if let Some(first) = prompt.as_deref().and_then(|p| p.lines().next()) {
                let first: String = first.chars().take(200).collect();
                out.push_str(&format!("blocked_prompt: {first}\n"));
            }
        }
    }
    push_waiting_gates(&mut out, conn, run);
    let run_chain = conductor_core::workflow::run_chain_if_failed(conn, run);
    if let Some(cause) = conductor_core::workflow::format_failure_cause(&run_chain) {
        out.push_str(&format!("cause: {cause}\n"));
    }
    if let Some(slug) = worktree_slug {
        out.push_str(&format!("worktree_slug: {slug}\n"));
    }
    if let Some(branch) = worktree_branch {
        out.push_str(&format!("worktree_branch: {branch}\n"));
    }
    // Aggregated usage metrics (populated on completion)
    let llm_metrics = run
        .extensions
        .get::<conductor_core::workflow::LlmRunMetrics>();
    let has_metrics = llm_metrics.is_some() || run.total_duration_ms.is_some();
    if has_metrics {
        out.push('\n');
        if let (Some(cost), Some(turns), Some(dur_ms)) = (
            llm_metrics.as_ref().and_then(|m| m.total_cost_usd),
            llm_metrics.as_ref().and_then(|m| m.total_turns),
            run.total_duration_ms,
        ) {
            out.push_str(&format!(
                "cost: ${cost:.4}   turns: {turns}   duration: {:.1}s\n",
                dur_ms as f64 / 1000.0
            ));
        }
        if let (Some(inp), Some(out_t)) = (
            llm_metrics.as_ref().and_then(|m| m.total_input_tokens),
            llm_metrics.as_ref().and_then(|m| m.total_output_tokens),
        ) {
            let cache_read = llm_metrics
                .as_ref()
                .and_then(|m| m.total_cache_read_input_tokens)
                .unwrap_or(0);
            let cache_create = llm_metrics
                .as_ref()
                .and_then(|m| m.total_cache_creation_input_tokens)
                .unwrap_or(0);
            out.push_str(&format!(
                "tokens: {inp} in / {out_t} out (cache: {cache_read} read / {cache_create} created)\n"
            ));
        }
        if let Some(ref model) = llm_metrics.as_ref().and_then(|m| m.model.clone()) {
            out.push_str(&format!("model: {model}\n"));
        }
    }
    out.push_str("\nsteps:\n");
    // "attempt x of up to y" for steps that can run more than once; a failed lookup
    // leaves the lines unlabelled (and logs) rather than hiding the run.
    let attempts = conductor_core::workflow::step_attempts_or_empty(conn, &run.id, steps);
    // The pool of each running or waiting step (#4189), read once.
    let pools = read_step_pools(conn, steps.iter().any(is_active_step));
    // The stuck signs of the run's steps (#4090), read once.
    let stuck_signs =
        conductor_core::workflow::stuck_signs::signs_of_run_tree_or_none(conn, &run.id);
    for step in steps {
        let attempt = attempts
            .get(&step.id)
            .map(|a| format!(" ({})", a.label()))
            .unwrap_or_default();
        // An attempt stopped at its turn limit that went on isn't a failure (#4089).
        let status = match conductor_core::workflow::turn_limit::continued_after(step, steps) {
            Some(turns) => conductor_core::workflow::turn_limit::continued_label(turns),
            None => step.status.to_string(),
        };
        out.push_str(&format!(
            "  {} [{status}]{attempt}: {}\n",
            step.step_name,
            step.result_text.as_deref().unwrap_or("")
        ));
        let is_call = conductor_core::workflow::is_workflow_call_step(step);
        if let (true, Some(child)) = (is_call, step.child_run_id.as_deref()) {
            out.push_str(&format!("    child_run_id: {child}\n"));
        }
        if is_active_step(step) {
            let pool = step_pool_name(conn, pools.as_ref(), step);
            out.push_str(&format!("    pool: {pool}\n"));
        }
        if let Some(line) = conductor_core::workflow::script_progress_line(step, now) {
            out.push_str(&format!("    progress: {line}\n"));
        }
        // What the script says it waits for (#4616).
        if let Some(text) = conductor_core::workflow::step_script_wait_text(step) {
            out.push_str(&format!("    {text}\n"));
        }
        for sign in conductor_core::workflow::stuck_signs::signs_for_step(&stuck_signs, &step.id) {
            out.push_str(&format!("    {}\n", sign.line()));
        }
        // Reads the step's log, so only for running agent steps.
        if let Some(progress) =
            conductor_core::workflow::running_step_progress(conn, step, now, "    ")
        {
            out.push_str(&progress);
        }
        if let Some(err) = step.step_error.as_deref() {
            if !err.is_empty() && step.result_text.as_deref() != Some(err) {
                out.push_str(&format!("    step_error: {err}\n"));
            }
        }
        if let Some(excerpt) = conductor_core::workflow::step_output_error_excerpt(conn, step) {
            out.push_str(&format!("    {excerpt}\n"));
        }
        // Shown for completed script steps too, so success-path warnings are visible. For a
        // failed step `step_error` may already hold the stderr tail; it is short, so the
        // excerpt is not deduplicated against it.
        if let Some(block) =
            conductor_core::workflow::script_stderr_block(step, "conductor_get_step_log", "    ")
        {
            out.push_str(&block);
        }
        out.push_str(&conductor_core::workflow::render_step_failure_tree(
            conn, step, &run_chain, 4,
        ));
    }
    out
}

/// Return the tail of the most recent Claude Code conversation log for a worktree.
///
/// Looks in `<claude_config_dir>/projects/<escaped>/` where `<escaped>` is the
/// worktree path with every `/` replaced by `-`. Falls back to `~/.claude` when
/// `claude_config_dir` is `None`. Returns `None` on any error or if no relevant
/// messages are found.
pub(crate) fn conversation_log_tail(
    worktree_path: &Path,
    claude_config_dir: Option<&Path>,
) -> Option<String> {
    let escaped = worktree_path.to_str()?.replace('/', "-");
    let base = match claude_config_dir {
        Some(dir) => dir.to_path_buf(),
        None => {
            let home = std::env::var("HOME").ok()?;
            PathBuf::from(home).join(".claude")
        }
    };
    let projects_dir = base.join("projects").join(&escaped);
    conversation_log_tail_from_dir(&projects_dir)
}

/// Inner implementation: read the most-recently-modified JSONL from `projects_dir`
/// and return the last 20 user/assistant messages. Separated for testability.
pub(crate) fn conversation_log_tail_from_dir(projects_dir: &Path) -> Option<String> {
    // Collect all .jsonl files, pick the most recently modified.
    let entries = std::fs::read_dir(projects_dir).ok()?;
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        if let Ok(mtime) = std::fs::metadata(&path).and_then(|m| m.modified()) {
            if best.as_ref().is_none_or(|(t, _)| mtime > *t) {
                best = Some((mtime, path));
            }
        }
    }
    let log_path = best?.1;

    // Ring-buffer the last 20 user/assistant messages, streaming line-by-line
    // to avoid buffering the entire (potentially large) JSONL file into memory.
    let file = std::fs::File::open(&log_path).ok()?;
    let reader = std::io::BufReader::new(file);
    let mut ring: VecDeque<String> = VecDeque::with_capacity(20);
    for line in reader.lines() {
        let line = line.ok().unwrap_or_default();
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let msg_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if msg_type != "user" && msg_type != "assistant" {
            continue;
        }
        // Extract text content.
        let text = match val.get("message").and_then(|m| m.get("content")) {
            Some(Value::String(s)) => s.chars().take(500).collect::<String>(),
            Some(Value::Array(blocks)) => {
                let mut parts = String::new();
                for block in blocks {
                    if block.get("type").and_then(|t| t.as_str()) == Some("text") {
                        if let Some(t) = block.get("text").and_then(|v| v.as_str()) {
                            parts.push_str(t);
                        }
                    }
                }
                parts.chars().take(500).collect::<String>()
            }
            _ => continue,
        };
        if text.is_empty() {
            continue;
        }
        if ring.len() == 20 {
            ring.pop_front();
        }
        ring.push_back(format!("[{msg_type}]\n{text}\n"));
    }

    if ring.is_empty() {
        return None;
    }
    Some(ring.into_iter().collect::<String>())
}

/// Like `format_run_detail` but also appends the conversation log tail when available. `now` is
/// the time the running steps and a usage limit are shown at.
pub(crate) fn format_run_detail_with_log(
    conn: &rusqlite::Connection,
    run: &conductor_core::workflow::ConductorWorkflowRun,
    steps: &[conductor_core::workflow::WorkflowRunStep],
    claude_config_dir: Option<&Path>,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let (wt_slug, wt_branch, wt_path) = resolve_worktree_info(conn, run);
    let mut out = format_run_detail(
        conn,
        run,
        steps,
        wt_slug.as_deref(),
        wt_branch.as_deref(),
        now,
    );
    if let Some(line) = conductor_core::usage::limit::render_usage_limit(run, now) {
        out.push_str(&format!("{line}\n"));
    }
    if let Some(path) = wt_path {
        if let Some(log) = conversation_log_tail(&path, claude_config_dir) {
            out.push_str("\nconversation log (last 20 messages):\n");
            out.push_str(&log);
        }
    }
    out
}

/// Resolve the worktree slug, branch, and filesystem path for a workflow run.
/// Returns `(slug, branch, path)` — all `None` if there is no worktree or it has been deleted.
pub(crate) fn resolve_worktree_info(
    conn: &rusqlite::Connection,
    run: &conductor_core::workflow::ConductorWorkflowRun,
) -> (Option<String>, Option<String>, Option<std::path::PathBuf>) {
    let wt_id = match run.worktree_id.as_deref() {
        Some(id) => id,
        None => return (None, None, None),
    };
    let config = match conductor_core::config::load_config() {
        Ok(c) => c,
        Err(_) => return (None, None, None),
    };
    match conductor_core::worktree::WorktreeManager::new(conn, &config).get_by_id(wt_id) {
        Ok(wt) => {
            let path = Some(std::path::PathBuf::from(&wt.path));
            (Some(wt.slug), Some(wt.branch), path)
        }
        Err(_) => (None, None, None),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn bare_run() -> conductor_core::workflow::ConductorWorkflowRun {
        let (_f, conductor) = crate::mcp::tools::test_helpers::make_test_conductor();
        let id =
            crate::mcp::tools::test_helpers::create_list_run(&conductor.conn, "wf", None, None);
        conductor_core::workflow::get_workflow_run(&conductor.conn, &id)
            .expect("get run")
            .expect("run exists")
    }

    #[test]
    fn run_extra_lines_empty_when_nothing_recorded() {
        assert_eq!(format_run_extra_lines(&bare_run(), None), "");
    }

    #[test]
    fn run_extra_lines_report_a_stopped_run() {
        let mut run = bare_run();
        run.stop_reason = Some("not merged: review is stale".into());
        assert_eq!(
            format_run_extra_lines(&run, None),
            "outcome: stopped\nstop_reason: not merged: review is stale\n"
        );
    }

    #[test]
    fn run_extra_lines_report_a_refused_run() {
        let mut run = bare_run();
        run.stop_reason = Some("refused: QA merges release PRs".into());
        run.refused = Some(conductor_core::workflow::RunRefusal {
            reason: "QA merges release PRs".into(),
        });
        assert_eq!(
            format_run_extra_lines(&run, None),
            "outcome: stopped\nrefused: QA merges release PRs\n"
        );
    }

    #[test]
    fn run_extra_lines_ticket_line() {
        assert_eq!(
            format_run_extra_lines(&bare_run(), Some("123")),
            "ticket: 123\n"
        );
    }

    #[test]
    fn run_extra_lines_pr_key_fallback_and_precedence() {
        let mut run = bare_run();
        run.run.inputs.insert("pr".into(), "7".into());
        assert_eq!(format_run_extra_lines(&run, None), "pr: 7\n");
        run.run.inputs.insert("pr_number".into(), "9".into());
        assert_eq!(format_run_extra_lines(&run, None), "pr: 9\n");
    }

    #[test]
    fn run_extra_lines_empty_pr_number_is_skipped() {
        let mut run = bare_run();
        run.run.inputs.insert("pr_number".into(), String::new());
        assert_eq!(format_run_extra_lines(&run, None), "");
    }

    fn make_test_conductor() -> (TestDb, Conductor) {
        use conductor_core::config::Config;
        use conductor_core::db::open_database;
        let file = TestDb::new();
        let path = file.path().to_path_buf();
        let conn = open_database(&path).expect("open_database");
        let config = Config::default();
        (file, Conductor { conn, config })
    }

    // -- format_run_detail ----------------------------------------------------

    use conductor_core::test_helpers::{insert_test_wf_run, insert_test_wf_step, TestDb};

    fn run_detail(conn: &rusqlite::Connection, run_id: &str) -> String {
        let run = conductor_core::workflow::get_workflow_run(conn, run_id)
            .unwrap()
            .unwrap();
        let steps = conductor_core::workflow::get_workflow_steps(conn, run_id).unwrap();
        format_run_detail(
            conn,
            &run,
            &steps,
            None,
            None,
            conductor_core::test_helpers::t0(),
        )
    }

    #[test]
    fn test_format_run_detail_labels_repeated_steps_only() {
        let (_f, conductor) = make_test_conductor();
        let conn = &conductor.conn;
        insert_test_wf_run(conn, "r1", "wf", "running", None);
        let def = conductor_core::workflow::parse_workflow_str(
            r#"
workflow wf {
  meta {
    description = "x"
    trigger     = "manual"
    targets     = ["worktree"]
  }
  script build { run = "b.sh" }
  script lint { run = "l.sh" }
  script build { run = "b.sh" }
}
"#,
            "wf.wf",
        )
        .unwrap();
        conn.execute(
            "UPDATE workflow_runs SET definition_snapshot = ?1 WHERE id = 'r1'",
            [serde_json::to_string(&def).unwrap()],
        )
        .unwrap();
        for (id, name, pos) in [("s1", "build", 0), ("s2", "lint", 1), ("s3", "build", 2)] {
            insert_test_wf_step(
                conn,
                id,
                "r1",
                name,
                "actor",
                "completed",
                pos,
                "2026-01-01T00:00:01Z",
                None,
                None,
            );
        }
        let out = run_detail(conn, "r1");
        let line = |name: &str, n: usize| {
            out.lines()
                .filter(|l| l.trim_start().starts_with(&format!("{name} [")))
                .nth(n)
                .unwrap_or_else(|| panic!("no {name} line {n} in:\n{out}"))
                .to_string()
        };
        assert!(line("build", 0).contains("(attempt 1 of up to 2)"));
        assert!(line("build", 1).contains("(attempt 2 of up to 2)"));
        assert!(!line("lint", 0).contains("attempt"));
    }

    #[test]
    fn test_format_run_detail_shows_child_run_and_nested_cause() {
        let (_f, conductor) = make_test_conductor();
        let conn = &conductor.conn;
        insert_test_wf_run(conn, "r1", "iterate-pr", "failed", None);
        insert_test_wf_run(conn, "r2", "review-pr", "failed", None);
        let same = Some("Sub-workflow 'review-pr' failed");
        insert_test_wf_step(
            conn,
            "s1",
            "r1",
            "workflow:review-pr",
            "workflow",
            "failed",
            0,
            "2026-01-01T00:00:01Z",
            Some("r2"),
            same,
        );
        insert_test_wf_step(
            conn,
            "s2",
            "r2",
            "submit-review",
            "script",
            "failed",
            0,
            "2026-01-01T00:00:02Z",
            None,
            Some("exited 1: mktemp: File exists"),
        );
        let out = run_detail(conn, "r1");
        assert!(out.contains(
            "cause: workflow:review-pr › submit-review: exited 1: mktemp: File exists\n"
        ));
        assert!(out.contains("    child_run_id: r2\n"));
        assert!(out.contains("    └ [FAIL] submit-review: exited 1: mktemp: File exists\n"));
        assert!(
            !out.contains("step_error:"),
            "identical step_error is not repeated"
        );
    }

    #[test]
    fn test_format_run_detail_shows_blocked_on_for_waiting_run() {
        let (_f, conductor) = make_test_conductor();
        let conn = &conductor.conn;
        insert_test_wf_run(conn, "r1", "wf", "waiting", None);
        conn.execute(
            "UPDATE workflow_runs SET blocked_on = :b WHERE id = 'r1'",
            rusqlite::named_params! { ":b": r#"{"type":"human_review","gate_name":"plan-review","prompt":"Review the plan\nsecond line","options":[]}"# },
        )
        .unwrap();
        let out = run_detail(conn, "r1");
        assert!(out.contains("status: waiting\n"), "{out}");
        assert!(
            out.contains("blocked_on: human_review gate 'plan-review'\n"),
            "{out}"
        );
        assert!(out.contains("blocked_prompt: Review the plan\n"), "{out}");
        assert!(!out.contains("second line"), "{out}");
    }

    /// A queued run whose gate a person answered waits for a free slot, still `waiting` (#3929):
    /// the resource names the answered gate, and not the pool as what blocks the run.
    #[test]
    fn test_format_run_detail_shows_the_slot_wait_instead_of_a_stale_blocked_on() {
        let (_f, conductor) = make_test_conductor();
        let conn = &conductor.conn;
        conductor_core::test_helpers::insert_test_repo(conn, "repo1", "alpha", "/tmp/alpha");
        insert_test_wf_run(conn, "run1", "ticket-to-pr", "waiting", None);
        insert_test_wf_step(
            conn,
            "g1",
            "run1",
            "human_review",
            "gate",
            "completed",
            0,
            "2026-01-01T00:00:00Z",
            None,
            None,
        );
        conn.execute(
            "UPDATE workflow_run_steps SET gate_type = 'human_review', \
             gate_approved_at = '2026-01-01T00:01:00Z', gate_approved_by = 'someone', \
             ended_at = '2026-01-01T00:01:00Z' WHERE id = 'g1'",
            [],
        )
        .unwrap();
        let item = conductor_core::queue::insert_item(conn, "repo1", "1");
        conductor_core::queue::edit_item(conn, &item, |item| {
            item.state = conductor_core::queue::QueueState::Gated;
            item.workflow_run_id = Some("run1".into());
        })
        .unwrap();
        conductor_core::queue::suspend_for_slot(conn, "run1", "implement");

        let out = run_detail(conn, "run1");
        assert!(out.contains("status: waiting\n"), "{out}");
        assert!(
            out.contains("wait: Waiting for a free queue slot (answered at human_review)\n"),
            "{out}"
        );
        assert!(!out.contains("blocked_on:"), "{out}");
        assert!(!out.contains("blocked_prompt:"), "{out}");
    }

    #[test]
    fn test_format_run_detail_lists_waiting_gates_of_the_run_tree() {
        let (_f, conductor) = make_test_conductor();
        let conn = &conductor.conn;
        insert_test_wf_run(conn, "r1", "wf", "running", None);
        insert_test_wf_run(conn, "kid", "child", "waiting", None);
        conn.execute(
            "UPDATE workflow_runs SET parent_workflow_run_id = 'r1' WHERE id = 'kid'",
            [],
        )
        .unwrap();
        assert!(!run_detail(conn, "r1").contains("waiting_gates"));
        conductor_core::test_helpers::insert_test_wf_step(
            conn,
            "g1",
            "kid",
            "human_review",
            "gate",
            "waiting",
            0,
            "2026-01-01T00:00:00Z",
            None,
            None,
        );
        let gates = "waiting_gates:\n  - human_review [human_review] run_id: kid step_id: g1\n";
        for run in ["r1", "kid"] {
            let out = run_detail(conn, run);
            assert!(out.contains(gates), "{out}");
        }
    }

    #[test]
    fn test_format_run_detail_prints_step_error_that_differs_from_result() {
        let (_f, conductor) = make_test_conductor();
        let conn = &conductor.conn;
        insert_test_wf_run(conn, "r1", "wf", "failed", None);
        insert_test_wf_step(
            conn,
            "s1",
            "r1",
            "build",
            "script",
            "failed",
            0,
            "2026-01-01T00:00:01Z",
            None,
            Some("same"),
        );
        conn.execute(
            "UPDATE workflow_run_steps SET step_error = 'different' WHERE id = 's1'",
            [],
        )
        .unwrap();
        assert!(run_detail(conn, "r1").contains("    step_error: different\n"));
    }

    #[test]
    fn test_format_run_detail_shows_script_stderr_excerpt() {
        let (_f, conductor) = make_test_conductor();
        let conn = &conductor.conn;
        insert_test_wf_run(conn, "r1", "wf", "completed", None);
        for (id, name, role) in [("s1", "build", "script"), ("s2", "plan", "actor")] {
            insert_test_wf_step(
                conn,
                id,
                "r1",
                name,
                role,
                "completed",
                0,
                "2026-01-01T00:00:01Z",
                None,
                None,
            );
        }
        let with_err =
            std::env::temp_dir().join(format!("res-script-{}.log", conductor_core::new_id()));
        std::fs::write(
            &with_err,
            "--- stderr ---\nwarning: flaky\n--- stdout (outside FLOW_OUTPUT) ---\nchatter\n",
        )
        .unwrap();
        // The actor step's log must not be read, even though it has an output_file.
        conn.execute(
            "UPDATE workflow_run_steps SET output_file = ?1 WHERE id IN ('s1', 's2')",
            [with_err.to_string_lossy()],
        )
        .unwrap();
        let out = run_detail(conn, "r1");
        assert!(
            out.contains(
                "    stderr (last 1 lines; full log: conductor_get_step_log):\n      warning: flaky\n"
            ),
            "got: {out}"
        );
        assert_eq!(out.matches("stderr (last").count(), 1, "got: {out}");
        assert!(!out.contains("chatter"), "got: {out}");

        std::fs::write(&with_err, "--- stdout (outside FLOW_OUTPUT) ---\nchatter\n").unwrap();
        assert!(!run_detail(conn, "r1").contains("stderr (last"));
        std::fs::remove_file(with_err).ok();
    }

    #[test]
    fn test_format_run_detail_shows_parsed_block_excerpt_for_output_error() {
        use conductor_core::agent::AgentManager;
        let (_f, conductor) = make_test_conductor();
        let conn = &conductor.conn;
        insert_test_wf_run(conn, "r1", "wf", "failed", None);
        insert_test_wf_step(
            conn,
            "s1",
            "r1",
            "plan",
            "actor",
            "failed",
            0,
            "2026-01-01T00:00:01Z",
            None,
            None,
        );
        let mgr = AgentManager::new(conn);
        let agent = mgr.create_run(None, "agent", None).unwrap();
        mgr.update_run_completed(
            &agent.id,
            None,
            Some("text\n<<<FLOW_OUTPUT>>>\n{\"markers\": [bad]}\n<<<END_FLOW_OUTPUT>>>"),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        conn.execute(
            "UPDATE workflow_run_steps SET child_run_id = ?1, \
             step_error = 'structured output validation: Invalid JSON in FLOW_OUTPUT: x' \
             WHERE id = 's1'",
            [&agent.id],
        )
        .unwrap();
        let out = run_detail(conn, "r1");
        assert!(
            out.contains("    parsed FLOW_OUTPUT block (line 2 of result): {\"markers\": [bad]}\n"),
            "got: {out}"
        );
    }

    #[test]
    fn test_format_run_detail_multi_level_chain_shows_intermediate_child() {
        let (_f, conductor) = make_test_conductor();
        let conn = &conductor.conn;
        for (id, name) in [("r1", "a"), ("r2", "b"), ("r3", "c")] {
            insert_test_wf_run(conn, id, name, "failed", None);
        }
        insert_test_wf_step(
            conn,
            "s1",
            "r1",
            "workflow:b",
            "workflow",
            "failed",
            0,
            "2026-01-01T00:00:01Z",
            Some("r2"),
            Some("Sub-workflow 'b' failed"),
        );
        insert_test_wf_step(
            conn,
            "s2",
            "r2",
            "workflow:c",
            "workflow",
            "failed",
            0,
            "2026-01-01T00:00:02Z",
            Some("r3"),
            Some("Sub-workflow 'c' failed"),
        );
        insert_test_wf_step(
            conn,
            "s3",
            "r3",
            "leaf",
            "script",
            "failed",
            0,
            "2026-01-01T00:00:03Z",
            None,
            Some("exited 2"),
        );
        let out = run_detail(conn, "r1");
        assert!(out.contains("    └ [FAIL] workflow:c (child r3)\n"));
        assert!(out.contains("      └ [FAIL] leaf: exited 2\n"));
    }

    #[test]
    fn test_format_run_detail_hides_child_run_id_for_non_workflow_step() {
        let (_f, conductor) = make_test_conductor();
        let conn = &conductor.conn;
        insert_test_wf_run(conn, "r1", "wf", "failed", None);
        insert_test_wf_step(
            conn,
            "s1",
            "r1",
            "agent-step",
            "actor",
            "failed",
            0,
            "2026-01-01T00:00:01Z",
            Some("agent-run-1"),
            Some("agent failed"),
        );
        let out = run_detail(conn, "r1");
        assert!(!out.contains("child_run_id:"));
        assert!(!out.contains("└ [FAIL]"));
    }

    // -- read_resource_by_uri -----------------------------------------------

    #[test]
    fn test_read_resource_unknown_uri_returns_error() {
        let (_f, conductor) = make_test_conductor();
        let result = read_resource_by_uri(&conductor, "conductor://does-not-exist/foo");
        assert!(result.is_err(), "unknown URI should be an error");
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("Unknown conductor://"),
            "error message should mention unknown URI, got: {msg}"
        );
    }

    #[test]
    fn test_read_resource_repos_empty_db() {
        let (_f, conductor) = make_test_conductor();
        let result = read_resource_by_uri(&conductor, "conductor://repos").expect("should succeed");
        assert!(
            result.contains("No repos registered"),
            "expected empty message, got: {result}"
        );
    }

    #[test]
    fn test_read_resource_repo_not_found() {
        let (_f, conductor) = make_test_conductor();
        let result = read_resource_by_uri(&conductor, "conductor://repo/no-such-repo");
        assert!(result.is_err(), "missing repo should be an error");
    }

    #[test]
    fn test_read_resource_tickets_unknown_repo() {
        let (_f, conductor) = make_test_conductor();
        let result = read_resource_by_uri(&conductor, "conductor://tickets/ghost-repo");
        assert!(result.is_err(), "unknown repo should produce an error");
    }

    #[test]
    fn test_read_resource_worktrees_unknown_repo() {
        let (_f, conductor) = make_test_conductor();
        let result = read_resource_by_uri(&conductor, "conductor://worktrees/ghost-repo");
        assert!(result.is_err());
    }

    #[test]
    fn test_read_resource_runs_unknown_repo() {
        let (_f, conductor) = make_test_conductor();
        let result = read_resource_by_uri(&conductor, "conductor://runs/ghost-repo");
        assert!(result.is_err());
    }

    #[test]
    fn test_read_resource_run_not_found() {
        let (_f, conductor) = make_test_conductor();
        let result = read_resource_by_uri(&conductor, "conductor://run/01HXXXXXXXXXXXXXXXXXXXXXXX");
        assert!(result.is_err(), "non-existent run_id should be an error");
    }

    #[test]
    fn test_read_resource_workflows_unknown_repo() {
        let (_f, conductor) = make_test_conductor();
        let result = read_resource_by_uri(&conductor, "conductor://workflows/ghost-repo");
        assert!(result.is_err());
    }

    // -- tool_list_workflows / resource conductor://workflows/ ---------------

    /// Write a minimal `.conductor/workflows/<name>.wf` file under a temp dir
    /// and return the temp dir (kept alive).
    fn make_wf_dir_with_workflow(name: &str, content: &str) -> tempfile::TempDir {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let wf_dir = dir.path().join(".conductor").join("workflows");
        std::fs::create_dir_all(&wf_dir).expect("create workflow dir");
        std::fs::write(wf_dir.join(format!("{name}.wf")), content).expect("write wf file");
        dir
    }

    #[test]
    fn test_resource_workflows_includes_input_schema() {
        // The resource handler conductor://workflows/<slug> must include input schemas,
        // consistent with the tool handler.
        use conductor_core::config::load_config;
        use conductor_core::db::open_database;
        use conductor_core::repo::RepoManager;

        let wf_content = r#"
workflow build {
    meta { description = "Build workflow" trigger = "manual" targets = ["worktree"] }
    inputs {
        branch required
    }
    call builder
}
"#;
        let wf_dir = make_wf_dir_with_workflow("build", wf_content);
        let repo_path = wf_dir.path().to_str().unwrap();

        let (_f, conductor) = make_test_conductor();
        {
            let conn = open_database(_f.path()).expect("open db");
            let config = load_config().expect("load config");
            RepoManager::new(&conn, &config)
                .register("my-repo", repo_path, "https://github.com/x/y", None)
                .expect("register repo");
        }

        let result = read_resource_by_uri(&conductor, "conductor://workflows/my-repo")
            .expect("resource read should succeed");

        assert!(
            result.contains("name: build"),
            "missing name; got: {result}"
        );
        assert!(
            result.contains("inputs:"),
            "resource should include inputs section; got: {result}"
        );
        assert!(
            result.contains("name: branch"),
            "missing branch input; got: {result}"
        );
        assert!(
            result.contains("required: true"),
            "branch should be required; got: {result}"
        );
        drop(wf_dir);
    }

    // -- conversation_log_tail ----------------------------------------------
    //
    // Tests call `conversation_log_tail_from_dir` directly so we can pass a temp
    // directory path without mutating the HOME env var (which is not thread-safe
    // in parallel test runs).

    /// Write a minimal JSONL conversation log to the given path.
    fn write_jsonl(path: &std::path::Path, lines: &[serde_json::Value]) {
        use std::io::Write as _;
        let mut f = std::fs::File::create(path).expect("create jsonl");
        for line in lines {
            writeln!(f, "{}", line).expect("write line");
        }
    }

    /// Create a temp dir with a single `session.jsonl` containing `messages`,
    /// then call `conversation_log_tail_from_dir` on that dir.
    fn tail_from_messages(messages: &[serde_json::Value]) -> Option<String> {
        let dir = tempfile::TempDir::new().expect("tmpdir");
        write_jsonl(&dir.path().join("session.jsonl"), messages);
        conversation_log_tail_from_dir(dir.path())
    }

    #[test]
    fn test_conversation_log_tail_nonexistent_dir() {
        // A non-existent directory returns None.
        let result = conversation_log_tail_from_dir(std::path::Path::new(
            "/tmp/no-such-conductor-test-dir-xyz",
        ));
        assert!(result.is_none());
    }

    #[test]
    fn test_conversation_log_tail_empty_log() {
        // A JSONL file with no user/assistant messages returns None.
        let result = tail_from_messages(&[
            serde_json::json!({"type": "system", "message": {"content": "setup"}}),
        ]);
        assert!(result.is_none());
    }

    #[test]
    fn test_conversation_log_tail_skips_non_user_assistant() {
        // Only "user" and "assistant" type entries should appear in the tail.
        let result = tail_from_messages(&[
            serde_json::json!({"type": "system", "message": {"content": "sys"}}),
            serde_json::json!({"type": "tool_result", "message": {"content": "tool"}}),
        ]);
        assert!(result.is_none(), "no user/assistant messages → None");
    }

    #[test]
    fn test_conversation_log_tail_string_content() {
        // Messages with string content are included.
        let result = tail_from_messages(&[
            serde_json::json!({"type": "user", "message": {"content": "Hello from user"}}),
            serde_json::json!({"type": "assistant", "message": {"content": "Hello from assistant"}}),
        ])
        .expect("should return Some");
        assert!(result.contains("Hello from user"), "got: {result}");
        assert!(result.contains("Hello from assistant"), "got: {result}");
        assert!(result.contains("[user]"), "got: {result}");
        assert!(result.contains("[assistant]"), "got: {result}");
    }

    #[test]
    fn test_conversation_log_tail_array_content_blocks() {
        // Messages with array content blocks (type=text) are concatenated; other
        // block types (e.g. tool_use) are ignored.
        let result = tail_from_messages(&[serde_json::json!({
            "type": "assistant",
            "message": {
                "content": [
                    {"type": "text", "text": "block one "},
                    {"type": "tool_use", "id": "xyz"},
                    {"type": "text", "text": "block two"}
                ]
            }
        })])
        .expect("should return Some");
        assert!(result.contains("block one"), "got: {result}");
        assert!(result.contains("block two"), "got: {result}");
        assert!(
            !result.contains("xyz"),
            "tool_use id should not appear; got: {result}"
        );
    }

    #[test]
    fn test_conversation_log_tail_ring_buffer_cap() {
        // Only the last 20 messages should be retained.
        let messages: Vec<_> = (0..30_u32)
            .map(|i| {
                serde_json::json!({
                    "type": "user",
                    "message": {"content": format!("msg-{i:03}")}
                })
            })
            .collect();
        let result = tail_from_messages(&messages).expect("should return Some");
        // First 10 messages (000–009) should have been evicted.
        for i in 0..10_u32 {
            assert!(
                !result.contains(&format!("msg-{i:03}")),
                "msg-{i:03} should have been evicted; got: {result}"
            );
        }
        // Last 20 messages (010–029) should be present.
        for i in 10..30_u32 {
            assert!(
                result.contains(&format!("msg-{i:03}")),
                "msg-{i:03} should be present; got: {result}"
            );
        }
    }

    #[test]
    fn test_conversation_log_tail_truncates_long_text() {
        // Individual message text is capped at 500 chars.
        let long_text = "x".repeat(1000);
        let result = tail_from_messages(&[
            serde_json::json!({"type": "user", "message": {"content": long_text}}),
        ])
        .expect("should return Some");
        let x_count = result.chars().filter(|&c| c == 'x').count();
        assert_eq!(x_count, 500, "expected 500 chars of text, got {x_count}");
    }

    #[test]
    fn test_conversation_log_tail_skips_empty_text() {
        // Messages that produce empty text (e.g. only tool_use blocks) are skipped.
        let result = tail_from_messages(&[serde_json::json!({
            "type": "assistant",
            "message": {
                "content": [{"type": "tool_use", "id": "abc"}]
            }
        })]);
        assert!(result.is_none(), "only tool_use content → no text → None");
    }

    // -- conversation_log_tail dispatch (explicit dir vs ~/ fallback) ----------

    #[test]
    fn test_conversation_log_tail_explicit_dir_used_when_provided() {
        // When an explicit claude_config_dir is provided, conversation_log_tail
        // should look in <claude_config_dir>/projects/<escaped_path>/ rather
        // than ~/.claude/projects/...
        let worktree_dir = tempfile::TempDir::new().expect("tmpdir");
        let worktree_path = worktree_dir.path();

        // Set up the expected projects sub-directory under a custom base dir.
        let custom_base = tempfile::TempDir::new().expect("tmpdir");
        let escaped = worktree_path.to_str().unwrap().replace('/', "-");
        let projects_dir = custom_base.path().join("projects").join(&escaped);
        std::fs::create_dir_all(&projects_dir).expect("create projects dir");
        write_jsonl(
            &projects_dir.join("session.jsonl"),
            &[serde_json::json!({"type": "user", "message": {"content": "custom dir message"}})],
        );

        let result = conversation_log_tail(worktree_path, Some(custom_base.path()));
        assert!(result.is_some(), "should find log in explicit custom dir");
        let text = result.unwrap();
        assert!(
            text.contains("custom dir message"),
            "should contain message from custom dir; got: {text}"
        );
    }

    #[test]
    fn test_conversation_log_tail_none_dir_returns_none_when_no_home_log() {
        // When claude_config_dir is None, the function falls back to ~/.claude.
        // Use a path that won't exist under ~/.claude/projects to get None back.
        let worktree_dir = tempfile::TempDir::new().expect("tmpdir");
        // Very unlikely to have a matching log for this path.
        let result = conversation_log_tail(worktree_dir.path(), None);
        // We can only assert this doesn't panic; result depends on developer's machine.
        let _ = result;
    }

    #[test]
    fn test_conversation_log_tail_explicit_dir_missing_returns_none() {
        // If an explicit dir is provided but has no matching projects subdir, returns None.
        let worktree_dir = tempfile::TempDir::new().expect("tmpdir");
        let custom_base = tempfile::TempDir::new().expect("tmpdir");
        // No projects sub-directory created — should return None gracefully.
        let result = conversation_log_tail(worktree_dir.path(), Some(custom_base.path()));
        assert!(
            result.is_none(),
            "missing projects subdir should return None"
        );
    }

    #[test]
    fn test_conversation_log_tail_picks_most_recent_file() {
        // When multiple JSONL files exist, the most recently modified one is used.
        let dir = tempfile::TempDir::new().expect("tmpdir");

        // Write the older file first so its mtime is earlier.
        let old_path = dir.path().join("old.jsonl");
        write_jsonl(
            &old_path,
            &[serde_json::json!({"type": "user", "message": {"content": "from old file"}})],
        );
        // Sleep briefly to ensure mtime differs between files.
        std::thread::sleep(std::time::Duration::from_millis(10));
        let new_path = dir.path().join("new.jsonl");
        write_jsonl(
            &new_path,
            &[serde_json::json!({"type": "user", "message": {"content": "from new file"}})],
        );

        let result = conversation_log_tail_from_dir(dir.path()).expect("should return Some");
        assert!(
            result.contains("from new file"),
            "should use newest file; got: {result}"
        );
        assert!(
            !result.contains("from old file"),
            "should not use old file; got: {result}"
        );
    }
}
