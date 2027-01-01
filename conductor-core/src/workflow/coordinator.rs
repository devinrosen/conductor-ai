//! Workflow coordinator: execute and resume workflow definitions via `runkon_flow::FlowEngine`.
//!
//! Contains the public entry-points (`execute_workflow_standalone`, `resume_workflow`, …) and
//! the private helpers they share.  The old conductor-core execution stack (`engine.rs`) has
//! been removed; this module is the canonical home for workflow orchestration logic.

use std::collections::HashMap;
use std::sync::Arc;

use rusqlite::Connection;

use crate::agent::AgentManager;
use crate::agent_config::AgentSpec;
use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::schema_config::SchemaIssue;
use crate::worktree::WorktreeManager;
use runkon_flow::dsl::WorkflowDef;

use super::manager::lease::StartLease;
use super::types::{
    PendingRunStart, WorkflowExecStandalone, WorkflowResumeInput, WorkflowResumeStandalone,
};
use super::WorkflowResult;
use super::{WorkflowRunStatus, WorkflowStepStatus};

/// Fill declared input defaults (and `"false"` for boolean inputs) for any
/// input the caller didn't supply. Never overwrites a supplied value and does
/// not check required inputs.
pub(crate) fn fill_workflow_input_defaults(
    workflow: &WorkflowDef,
    inputs: &mut HashMap<String, String>,
) {
    use runkon_flow::dsl::InputType;
    for input_decl in &workflow.inputs {
        if let Some(ref default) = input_decl.default {
            inputs
                .entry(input_decl.name.clone())
                .or_insert_with(|| default.clone());
        }
        // Boolean inputs default to "false" when absent.
        if input_decl.input_type == InputType::Boolean {
            inputs
                .entry(input_decl.name.clone())
                .or_insert_with(|| "false".to_string());
        }
    }
}

/// Names of the required workflow inputs that have no value in `inputs`, in
/// declaration order.
pub fn missing_required_workflow_inputs(
    workflow: &WorkflowDef,
    inputs: &HashMap<String, String>,
) -> Vec<String> {
    workflow
        .inputs
        .iter()
        .filter(|d| d.required && !inputs.contains_key(&d.name))
        .map(|d| d.name.clone())
        .collect()
}

/// Error if a required workflow input is missing from `inputs`.
pub fn check_required_workflow_inputs(
    workflow: &WorkflowDef,
    inputs: &HashMap<String, String>,
) -> Result<()> {
    if let Some(name) = missing_required_workflow_inputs(workflow, inputs).first() {
        return Err(ConductorError::Workflow(format!(
            "Missing required input: '{name}'. Use --input {name}=<value>."
        )));
    }
    Ok(())
}

/// Validate required workflow inputs are present and apply default values.
///
/// Returns an error if a required input is missing. Idempotent; also called
/// by `execute_workflow_standalone`, so every launcher gets defaults.
pub fn apply_workflow_input_defaults(
    workflow: &WorkflowDef,
    inputs: &mut HashMap<String, String>,
) -> Result<()> {
    check_required_workflow_inputs(workflow, inputs)?;
    fill_workflow_input_defaults(workflow, inputs);
    Ok(())
}

/// Fill an absent `ticket_id` input, if `workflow` declares one, from the run's
/// bound ticket (its ULID): the
/// caller's, `--ticket` or a queue item's, else the worktree's link. Call it
/// before the required-input check, so a workflow declaring `ticket_id required`
/// starts on a linked worktree without `--input ticket_id`, as smokes do (#3971).
/// An explicit input, even an empty one, wins; one naming another ticket is
/// refused later by `refuse_mismatched_ticket_input`.
/// An undeclared one is left out, so a filled value never trips
/// `refuse_foreign_ticket` on a workflow that runs across repos (`review-pr`).
pub fn fill_ticket_id_input(
    workflow: &WorkflowDef,
    inputs: &mut HashMap<String, String>,
    ticket_id: Option<&str>,
) {
    let declared = workflow.inputs.iter().any(|i| i.name == "ticket_id");
    if let Some(tid) = ticket_id.filter(|_| declared) {
        inputs
            .entry("ticket_id".to_string())
            .or_insert_with(|| tid.to_string());
    }
}

/// Fail when a declared input that must always have a value (it has a
/// `default =`, or it is `boolean`) is missing from `inputs`.
///
/// Deliberately separate from the fill: a future launcher or refactor that
/// skips or reorders the fill (the #3449 shape) fails loudly here instead of
/// handing scripts an empty value. A supplied empty string counts as a value.
///
/// runkon's engine also fails a run at start when a script `env` value uses an
/// unresolved input (runkon#210). This check stays as the earlier, friendlier
/// message: it runs before any run row exists and covers every defaulted or
/// boolean input, not just those used in `env`. The engine's check is the backstop.
pub(crate) fn check_declared_inputs_resolved(
    workflow: &WorkflowDef,
    inputs: &HashMap<String, String>,
) -> Result<()> {
    use runkon_flow::dsl::InputType;
    let missing: Vec<String> = workflow
        .inputs
        .iter()
        .filter(|d| d.default.is_some() || d.input_type == InputType::Boolean)
        .filter(|d| !inputs.contains_key(&d.name))
        .map(|d| {
            if d.input_type == InputType::Boolean {
                format!("'{}' (boolean)", d.name)
            } else {
                format!("'{}' (has a default)", d.name)
            }
        })
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(ConductorError::Workflow(format!(
        "workflow '{}': input(s) {} have no value at run start (the default was not applied)",
        workflow.name,
        missing.join(", ")
    )))
}

/// Validate that all agent definitions, prompt snippets, and output schemas
/// referenced in the workflow are resolvable from the given directories.
///
/// Called by both `execute_workflow` and `execute_workflow_standalone` before
/// any DB writes, so the function must be idempotent and free of side effects.
fn validate_workflow_resources(
    workflow: &WorkflowDef,
    working_dir: &str,
    repo_path: &str,
    extra_plugin_dirs: &[String],
    fallback: &runkon_flow::lookup::FallbackRoots,
) -> Result<()> {
    let mut all_agents = runkon_flow::dsl::collect_agent_names(&workflow.body);
    all_agents.extend(runkon_flow::dsl::collect_agent_names(&workflow.always));
    all_agents.sort();
    all_agents.dedup();

    let specs: Vec<AgentSpec> = all_agents.iter().map(AgentSpec::from).collect();
    let mut all_plugin_dirs = extra_plugin_dirs.to_vec();
    let mut seen: std::collections::HashSet<String> = all_plugin_dirs.iter().cloned().collect();
    for dir in workflow.collect_all_plugin_dirs() {
        if seen.insert(dir.clone()) {
            all_plugin_dirs.push(dir);
        }
    }
    let missing_agents = crate::agent_config::find_missing_agents_layered(
        working_dir,
        repo_path,
        &specs,
        Some(&workflow.name),
        &all_plugin_dirs,
        fallback,
    );
    if !missing_agents.is_empty() {
        return Err(ConductorError::Workflow(format!(
            "Missing agent definitions: {}. Run 'conductor workflow validate' for details.",
            missing_agents.join(", ")
        )));
    }

    let all_snippets = workflow.collect_all_snippet_refs();
    if !all_snippets.is_empty() {
        let missing_snippets = crate::prompt_config::find_missing_snippets_layered(
            working_dir,
            repo_path,
            &all_snippets,
            Some(&workflow.name),
            fallback,
        );
        if !missing_snippets.is_empty() {
            return Err(ConductorError::Workflow(format!(
                "Missing prompt snippets: {}. Check .conductor/prompts/ directory.",
                missing_snippets.join(", ")
            )));
        }
    }

    let all_schemas = workflow.collect_all_schema_refs();
    if !all_schemas.is_empty() {
        let schema_issues = crate::schema_config::check_schemas_layered(
            working_dir,
            repo_path,
            &all_schemas,
            Some(&workflow.name),
            fallback,
        );
        if !schema_issues.is_empty() {
            let details: Vec<String> = schema_issues
                .iter()
                .map(|issue| match issue {
                    SchemaIssue::Missing(name) => format!("missing: {name}"),
                    SchemaIssue::Invalid { name, error } => {
                        format!("invalid: {name}: {error}")
                    }
                })
                .collect();
            return Err(ConductorError::Workflow(format!(
                "Schema validation failed: {}",
                details.join(", ")
            )));
        }
    }

    Ok(())
}

/// Insert `value` under `key` only when the key is absent — existing caller-supplied
/// values are never overwritten. All inject_*_variables functions use this helper.
fn set_input(inputs: &mut HashMap<String, String>, key: &str, value: String) {
    inputs.entry(key.to_string()).or_insert(value);
}

fn inject_worktree_variables(
    wt: &crate::worktree::Worktree,
    repo_default_branch: &str,
    pr_number: Option<i64>,
    merged_inputs: &mut HashMap<String, String>,
) {
    let base = wt.effective_base(repo_default_branch);
    set_input(merged_inputs, "feature_base_branch", base.to_string());
    set_input(merged_inputs, "worktree_branch", wt.branch.clone());

    // Persist pr_number once at workflow start so downstream scripts see a
    // concrete value via `{{pr_number}}` regardless of their cwd at runtime.
    // `gh pr view` (cwd-dependent) inside scripts breaks on resume when the
    // engine's worktree-path resolution falls back to the repo root.
    if let Some(n) = pr_number {
        set_input(merged_inputs, "pr_number", n.to_string());
    }
}

fn inject_ticket_variables(
    ticket: &crate::tickets::Ticket,
    merged_inputs: &mut HashMap<String, String>,
) {
    set_input(merged_inputs, "ticket_id", ticket.id.clone());
    set_input(merged_inputs, "ticket_source_id", ticket.source_id.clone());
    set_input(
        merged_inputs,
        "ticket_source_type",
        ticket.source_type.clone(),
    );
    set_input(merged_inputs, "ticket_title", ticket.title.clone());
    set_input(merged_inputs, "ticket_body", ticket.body.clone());
    set_input(merged_inputs, "ticket_url", ticket.url.clone());
    set_input(merged_inputs, "ticket_raw_json", ticket.raw_json.clone());
}

/// The outcome of refreshing a run's ticket from its source (#3883).
#[derive(Debug)]
enum TicketRefresh {
    /// Fetched from the source and saved to the tickets table.
    Fresh(crate::tickets::Ticket),
    /// The stored copy, because the refresh failed for `reason`.
    Stored {
        ticket: crate::tickets::Ticket,
        reason: String,
    },
}

/// Refresh `ticket` from its source before a run starts (#3883), so a run started after
/// someone edited the issue sees the edited text in its `ticket_*` inputs. `fetch` reads
/// one ticket from the source (`TicketSource::fetch_one` in production; tests inject
/// one). The fresh copy is upserted into the tickets table, keeping the ticket's ID, so
/// child runs and later readers see it too. No notify hooks fire and no worktrees are
/// marked for closed tickets: those stay with a real sync. Any failure returns the
/// stored copy with the reason.
fn refresh_run_ticket(
    conn: &Connection,
    ticket: crate::tickets::Ticket,
    fetch: impl FnOnce(&crate::ticket_source::TicketSource, &str) -> Result<crate::tickets::TicketInput>,
) -> TicketRefresh {
    let stored =
        |ticket: crate::tickets::Ticket, reason: String| TicketRefresh::Stored { ticket, reason };
    let sources = match crate::issue_source::IssueSourceManager::new(conn).list(&ticket.repo_id) {
        Ok(s) => s,
        Err(e) => {
            return stored(
                ticket,
                format!("could not list the repo's issue sources: {e}"),
            )
        }
    };
    let Some(src) = sources
        .into_iter()
        .find(|s| s.source_type == ticket.source_type)
    else {
        let reason = format!(
            "no {} issue source is configured for the repo",
            ticket.source_type
        );
        return stored(ticket, reason);
    };
    let ts = match crate::ticket_source::TicketSource::from_issue_source(&src) {
        Ok(ts) => ts,
        Err(e) => return stored(ticket, first_line(&e.to_string())),
    };
    let input = match fetch(&ts, &ticket.source_id) {
        Ok(i) => i,
        Err(e) => return stored(ticket, first_line(&e.to_string())),
    };
    let syncer = crate::tickets::TicketSyncer::new(conn);
    if let Err(e) = syncer.upsert_tickets(&ticket.repo_id, &[input]) {
        return stored(ticket, format!("could not save the fetched copy: {e}"));
    }
    match syncer.get_by_id(&ticket.id) {
        Ok(t) => TicketRefresh::Fresh(t),
        Err(e) => stored(ticket, format!("could not re-read the saved copy: {e}")),
    }
}

/// The first non-empty line of `s`, trimmed, so a multi-line `gh` error doesn't flood the log.
fn first_line(s: &str) -> String {
    s.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_string()
}

/// [`refresh_run_ticket`], logging the outcome, and the ticket the run should use:
/// the fresh copy, or the stored one with a warning naming the reason and its age.
fn refresh_and_log_run_ticket(
    conn: &Connection,
    ticket: crate::tickets::Ticket,
    fetch: impl FnOnce(&crate::ticket_source::TicketSource, &str) -> Result<crate::tickets::TicketInput>,
) -> crate::tickets::Ticket {
    match refresh_run_ticket(conn, ticket, fetch) {
        TicketRefresh::Fresh(t) => {
            tracing::info!(
                "Refreshed ticket {} ({} #{}) from its source",
                t.id,
                t.source_type,
                t.source_id
            );
            t
        }
        TicketRefresh::Stored { ticket: t, reason } => {
            tracing::warn!(
                "Could not refresh ticket {} ({} #{}) from its source: {reason}; the run uses \
                 the copy synced at {}",
                t.id,
                t.source_type,
                t.source_id,
                t.synced_at
            );
            t
        }
    }
}

/// The ticket a run is about (#3711).
struct RunTicket {
    ticket: crate::tickets::Ticket,
    /// Resolved from the run's `ticket_id` input, not from the caller or the worktree link.
    from_input: bool,
}

/// The error for a `ticket_id` input that names no known ticket.
fn unknown_ticket_input_error(spec: &str, repo: Option<&crate::repo::Repo>) -> ConductorError {
    match repo {
        Some(r) => ConductorError::InvalidInput(format!(
            "ticket_id '{spec}' names no ticket in {slug}; run `conductor tickets sync {slug}` \
             (MCP conductor_sync_tickets) or link the worktree with --ticket",
            slug = r.slug
        )),
        None => ConductorError::InvalidInput(format!(
            "ticket_id '{spec}' names no ticket; run `conductor tickets sync` \
             (MCP conductor_sync_tickets) or link the worktree with --ticket"
        )),
    }
}

/// The ticket of another repo that `spec` names, with that repo's slug (#3781): a ticket
/// ULID or `<slug>#<n>`. A bare number always means the run's own repo, so it never
/// matches.
fn foreign_ticket(
    conn: &Connection,
    repo: &crate::repo::Repo,
    spec: &str,
) -> Result<Option<(crate::tickets::Ticket, String)>> {
    let syncer = crate::tickets::TicketSyncer::new(conn);
    let (slug, id) = crate::tickets::split_ticket_spec(spec);
    match syncer.get_by_id(id) {
        Ok(t) if t.repo_id == repo.id => return Ok(None),
        Ok(t) => {
            let slug = syncer.repo_slug(&t)?;
            return Ok(Some((t, slug)));
        }
        Err(ConductorError::TicketNotFound { .. }) => {}
        Err(e) => return Err(e),
    }
    let Some(slug) = slug.filter(|s| *s != repo.slug) else {
        return Ok(None);
    };
    for t in syncer.list_by_source_id(id)? {
        if syncer.repo_slug(&t)? == slug {
            return Ok(Some((t, slug.to_string())));
        }
    }
    Ok(None)
}

/// The error for a `ticket_id` input that names a ticket of another repo.
fn foreign_ticket_input_error(
    spec: &str,
    ticket: &crate::tickets::Ticket,
    ticket_repo: &str,
    repo: &crate::repo::Repo,
) -> ConductorError {
    ConductorError::InvalidInput(format!(
        "ticket_id '{spec}' is {ticket_repo}#{} (\"{}\"), a ticket of {ticket_repo}, but this \
         run is in {slug}; pass a ticket of {slug}",
        ticket.source_id,
        ticket.title,
        slug = repo.slug
    ))
}

/// Refuse a run in `repo` that is about another repo's ticket (#3781): its `ticket_id`
/// input names one, even where the caller's or the worktree's linked ticket wins, or the
/// workflow declares `ticket_id` and the resolved ticket is one. A workflow that doesn't
/// declare it (`review-pr`) still runs on a worktree linked to another repo's ticket.
fn refuse_foreign_ticket(
    conn: &Connection,
    workflow: &WorkflowDef,
    repo: &crate::repo::Repo,
    run_ticket: Option<&RunTicket>,
    inputs: &HashMap<String, String>,
) -> Result<()> {
    let declares_ticket = workflow.inputs.iter().any(|i| i.name == "ticket_id");
    // An input that is the run's own ticket ID may have been filled from it (#3971), so
    // a declared one is left to the run-ticket refusal below.
    let spec = inputs
        .get("ticket_id")
        .map(|s| s.trim())
        .filter(|s| !(declares_ticket && run_ticket.is_some_and(|rt| rt.ticket.id == *s)));
    if let Some(spec) = spec {
        if let Some((ticket, slug)) = foreign_ticket(conn, repo, spec)? {
            return Err(foreign_ticket_input_error(spec, &ticket, &slug, repo));
        }
    }
    match run_ticket {
        Some(rt) if declares_ticket && rt.ticket.repo_id != repo.id => {
            let ticket_repo = crate::tickets::TicketSyncer::new(conn).repo_slug(&rt.ticket)?;
            Err(ConductorError::InvalidInput(format!(
                "this run's ticket is {ticket_repo}#{} (\"{}\"), a ticket of {ticket_repo}, but \
                 the run is in {slug}; use a worktree linked to a ticket of {slug}",
                rt.ticket.source_id,
                rt.ticket.title,
                slug = repo.slug
            )))
        }
        _ => Ok(()),
    }
}

/// A ticket as an error message names it: `<slug>#N ("title")`.
fn describe_ticket(conn: &Connection, ticket: &crate::tickets::Ticket) -> Result<String> {
    let slug = crate::tickets::TicketSyncer::new(conn).repo_slug(ticket)?;
    Ok(format!(
        "{slug}#{} (\"{}\")",
        ticket.source_id, ticket.title
    ))
}

/// Refuse a run bound to `ticket` (by the caller, `--ticket`, a queue item or the
/// worktree's link) whose `ticket_id` or `ticket_source_id` input names another ticket
/// (#3953). Without this the input stays a stale value while every other `ticket_*`
/// variable describes the bound ticket. Empty and absent inputs, and inputs naming the
/// bound ticket, pass. The caller skips a run whose ticket came from the input itself.
/// Shared by the run itself and the MCP launcher, so the message lives in one place.
pub fn refuse_mismatched_ticket_input(
    conn: &Connection,
    repo: Option<&crate::repo::Repo>,
    ticket: &crate::tickets::Ticket,
    wt: Option<&crate::worktree::Worktree>,
    inputs: &HashMap<String, String>,
) -> Result<()> {
    let nonempty = |name: &str| inputs.get(name).map(|s| s.trim()).filter(|s| !s.is_empty());
    let mismatch =
        if let Some(v) = nonempty("ticket_id").filter(|v| !input_names_ticket(v, ticket, repo)) {
            Some(("ticket_id", v))
        } else {
            nonempty("ticket_source_id")
                .filter(|v| {
                    let id = match repo.filter(|r| r.id == ticket.repo_id) {
                        Some(r) => crate::tickets::spec_in_repo(v, &r.slug),
                        None => v.trim_start_matches('#').trim(),
                    };
                    id != ticket.source_id
                })
                .map(|v| ("ticket_source_id", v))
        };
    let Some((name, spec)) = mismatch else {
        return Ok(());
    };
    let syncer = crate::tickets::TicketSyncer::new(conn);
    let named = match repo {
        Some(r) => syncer.resolve_in_repo(r, spec),
        None => syncer.get_by_id(spec),
    };
    let named = match named {
        Ok(t) => Some(t),
        Err(ConductorError::InvalidInput(_) | ConductorError::TicketNotFound { .. }) => None,
        Err(e) => return Err(e),
    };
    let bound = describe_ticket(conn, ticket)?;
    let source = match wt.filter(|w| w.ticket_id.as_deref() == Some(ticket.id.as_str())) {
        Some(w) => format!("the ticket linked to worktree '{}'", w.slug),
        None => "the ticket the run was started for".to_string(),
    };
    let (what, fix) = match named {
        Some(t) => {
            let b = describe_ticket(conn, &t)?;
            (
                format!("names {b}"),
                format!("drop the input, or run on a worktree for {b}"),
            )
        }
        None => (
            "names no known ticket".to_string(),
            "drop the input".to_string(),
        ),
    };
    Err(ConductorError::InvalidInput(format!(
        "{name} '{spec}' {what}, but this run's ticket is {bound}, {source}; {fix}"
    )))
}

/// The ticket ID a run is bound to before its inputs are read: the launcher's
/// `caller` ticket ID, else the worktree's linked ticket.
fn bound_ticket_id<'a>(
    caller: Option<&'a str>,
    wt: Option<&'a crate::worktree::Worktree>,
) -> Option<&'a str> {
    caller.or_else(|| wt.and_then(|w| w.ticket_id.as_deref()))
}

/// Work out the ticket a run is about (#3711): the [`bound_ticket_id`], else a
/// non-empty `ticket_id` input resolved in `repo` (a ticket ULID, an issue number, `#N` or another source ID such as a Jira key).
/// An input that names no ticket is an error, so the run fails before it starts,
/// unless `lenient` (a dry run or smoke), where it stays a plain input.
fn resolve_run_ticket(
    conn: &Connection,
    caller: Option<&str>,
    wt: Option<&crate::worktree::Worktree>,
    repo: Option<&crate::repo::Repo>,
    inputs: &HashMap<String, String>,
    lenient: bool,
) -> Result<Option<RunTicket>> {
    let syncer = crate::tickets::TicketSyncer::new(conn);
    if let Some(tid) = bound_ticket_id(caller, wt) {
        return Ok(Some(RunTicket {
            ticket: syncer.get_by_id(tid)?,
            from_input: false,
        }));
    }
    Ok(
        resolve_ticket_input(conn, repo, inputs, lenient)?.map(|ticket| RunTicket {
            ticket,
            from_input: true,
        }),
    )
}

/// Resolve a non-empty `ticket_id` input in `repo` (a ticket ULID, an issue number, `#N`,
/// `<repo>#N` or another source ID such as a Jira key). `Ok(None)` when the input is absent or
/// empty, or, if `lenient` (a dry run or smoke), names no ticket: it stays a plain
/// input. Otherwise an input that names no ticket, or another repo's ticket, is an
/// error. Shared by the run itself and the MCP launcher, so the trim and the messages
/// live in one place.
pub fn resolve_ticket_input(
    conn: &Connection,
    repo: Option<&crate::repo::Repo>,
    inputs: &HashMap<String, String>,
    lenient: bool,
) -> Result<Option<crate::tickets::Ticket>> {
    let Some(spec) = inputs
        .get("ticket_id")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    let syncer = crate::tickets::TicketSyncer::new(conn);
    let found = match repo {
        Some(r) => syncer.resolve_in_repo(r, spec),
        None => syncer.get_by_id(spec),
    };
    match found {
        Ok(ticket) => Ok(Some(ticket)),
        Err(ConductorError::InvalidInput(_) | ConductorError::TicketNotFound { .. }) if lenient => {
            Ok(None)
        }
        Err(ConductorError::InvalidInput(_) | ConductorError::TicketNotFound { .. }) => {
            if let Some(r) = repo {
                if let Some((ticket, slug)) = foreign_ticket(conn, r, spec)? {
                    return Err(foreign_ticket_input_error(spec, &ticket, &slug, r));
                }
            }
            Err(unknown_ticket_input_error(spec, repo))
        }
        Err(e) => Err(e),
    }
}

/// Whether the `ticket_id` input `value` names `ticket`: its ULID, or its source ID
/// with an optional leading `#`, or `<slug>#` when `repo` is the ticket's own repo.
fn input_names_ticket(
    value: &str,
    ticket: &crate::tickets::Ticket,
    repo: Option<&crate::repo::Repo>,
) -> bool {
    let v = value.trim();
    let id = match repo.filter(|r| r.id == ticket.repo_id) {
        Some(r) => crate::tickets::spec_in_repo(v, &r.slug),
        None => v.trim_start_matches('#'),
    };
    v == ticket.id || id == ticket.source_id
}

fn inject_repo_variables(repo: &crate::repo::Repo, merged_inputs: &mut HashMap<String, String>) {
    set_input(merged_inputs, "repo_id", repo.id.clone());
    set_input(merged_inputs, "repo_path", repo.local_path.clone());
    set_input(merged_inputs, "repo_name", repo.slug.clone());
}

/// Position of the step named `name` among `(step_name, position)` pairs.
fn step_position(steps: &[(&str, i64)], name: &str) -> Option<i64> {
    steps.iter().find(|(n, _)| *n == name).map(|&(_, p)| p)
}

/// Which child workflows must start a fresh run on resume: all of them on
/// restart, otherwise every `workflow:<name>` step at or after `from_step`.
/// An unknown `from_step` yields none (the caller reports the error).
fn fresh_children_for(
    restart: bool,
    from_step: Option<&str>,
    steps: &[(&str, i64)],
) -> super::runkon_bridge::FreshChildren {
    use super::runkon_bridge::FreshChildren;
    if restart {
        return FreshChildren::All;
    }
    let Some(pos) = from_step.and_then(|f| step_position(steps, f)) else {
        return FreshChildren::None;
    };
    FreshChildren::Named(
        steps
            .iter()
            .filter(|&&(_, p)| p >= pos)
            .filter_map(|&(n, _)| n.strip_prefix("workflow:"))
            .map(String::from)
            .collect(),
    )
}

fn parent_run_id_opt(parent_run_id: &str) -> Option<String> {
    if parent_run_id.is_empty() {
        None
    } else {
        Some(parent_run_id.to_string())
    }
}

fn deserialize_workflow_snapshot(snapshot: &str) -> Result<runkon_flow::dsl::WorkflowDef> {
    serde_json::from_str(snapshot).map_err(|e| {
        ConductorError::Workflow(format!("Failed to deserialize workflow definition: {e}"))
    })
}

/// Watches one engine execution for a usage-limit failure (#3492). After a
/// top-level run's engine returns a failure it records the failure on the run
/// and (with `[usage] auto_resume`) starts its waiter. `enabled` is the gate
/// (top-level, not dry-run, not smoke); a disabled watch does nothing.
/// Errors are logged, never returned: they must not change the run's result.
struct UsageLimitWatch<'a> {
    shared_conn: &'a Arc<std::sync::Mutex<Connection>>,
    config: &'a Config,
    run_id: &'a str,
    since: chrono::DateTime<chrono::Utc>,
    conductor_bin_dir: Option<std::path::PathBuf>,
    db_path: std::path::PathBuf,
    enabled: bool,
}

impl UsageLimitWatch<'_> {
    /// The engine returned an error; cancellations and lost leases aren't failures.
    fn on_engine_error(&self, e: &runkon_flow::engine_error::EngineError) {
        if !is_cancel_or_lease_lost(e) {
            self.note();
        }
    }

    /// The engine returned a result; a result that didn't succeed may be a limit hit.
    fn on_result(&self, all_succeeded: bool) {
        if !all_succeeded {
            self.note();
        }
    }

    fn note(&self) {
        if !self.enabled {
            return;
        }
        let run_id = self.run_id;
        let guard = match lock_shared(self.shared_conn) {
            Ok(g) => g,
            Err(e) => {
                tracing::warn!(run_id, "usage-limit check skipped: {e}");
                return;
            }
        };
        let spawner = crate::usage::limit::DetachedWaiterSpawner {
            conductor_bin_dir: self.conductor_bin_dir.clone(),
            db_path: self.db_path.clone(),
        };
        if let Err(e) = crate::usage::limit::record_usage_limit_failure(
            &guard,
            self.config,
            run_id,
            self.since,
            chrono::Utc::now(),
            &spawner,
        ) {
            tracing::warn!(run_id, "recording a usage-limit failure failed: {e}");
        }
    }
}

/// Whether an engine error is a cancellation or a lost lease (not a failure to record).
fn is_cancel_or_lease_lost(e: &runkon_flow::engine_error::EngineError) -> bool {
    matches!(e, runkon_flow::engine_error::EngineError::Cancelled(_))
}

/// Acquire the shared SQLite connection mutex, mapping a poison error to a `ConductorError`.
fn lock_shared(
    conn: &Arc<std::sync::Mutex<Connection>>,
) -> Result<std::sync::MutexGuard<'_, Connection>> {
    conn.lock()
        .map_err(|e| ConductorError::Workflow(format!("db mutex poisoned: {e}")))
}

/// Kill any subprocess PIDs belonging to `run_id` after a LeaseLost cancellation.
///
/// Both `execute_workflow_standalone` and `resume_workflow` share this path.
fn terminate_subprocesses_on_lease_lost(
    shared_conn: &Arc<std::sync::Mutex<Connection>>,
    run_id: &str,
    context: &str,
) {
    match lock_shared(shared_conn) {
        Ok(guard) => {
            if let Err(te) = crate::workflow::terminate_subprocesses(&guard, run_id, None) {
                tracing::warn!("terminate_subprocesses on LeaseLost ({context}): {te}");
            }
        }
        Err(e) => tracing::warn!("lock_shared on LeaseLost ({context}): {e}"),
    }
}

/// Guard for active runs at depth 0.
///
/// Returns `Ok(())` when no active run is found, or when the active run is cancelled
/// because `force = true`.  Returns `Err(WorkflowRunAlreadyActive)` when an active
/// run exists and `force = false`.
///
/// Extracted to a standalone function so it can be tested in isolation against an
/// in-memory database without setting up a full engine.
pub(crate) fn guard_active_run(
    conn: &rusqlite::Connection,
    worktree_id: &str,
    force: bool,
) -> Result<()> {
    if let Some(active) = crate::workflow::get_active_run_for_worktree(conn, worktree_id)? {
        if force {
            tracing::info!(
                "Force override: cancelling active run {} to start new run",
                active.id
            );
            crate::workflow::cancel_run(conn, &active.id, "force override: new run requested")?;
        } else {
            return Err(ConductorError::WorkflowRunAlreadyActive {
                name: active.workflow_name.clone(),
            });
        }
    }
    Ok(())
}

/// Common components shared between `execute_workflow_standalone` and `resume_workflow`.
///
/// Built once by [`build_rk_engine_components`] and consumed into `ExecutionState`.
struct RkEngineComponents {
    persistence: Arc<dyn runkon_flow::traits::persistence::WorkflowPersistence>,
    action_registry: Arc<runkon_flow::traits::action_executor::ActionRegistry>,
    child_runner: Arc<dyn runkon_flow::engine::ChildWorkflowRunner>,
}

/// Variable-field arguments for constructing a fresh [`runkon_flow::engine::ExecutionState`].
///
/// Passed to [`build_rk_execution_state`] which centralises the zero-valued fields so
/// they cannot diverge between the execute and resume paths.
struct RkStateArgs {
    persistence: Arc<dyn runkon_flow::traits::persistence::WorkflowPersistence>,
    action_registry: Arc<runkon_flow::traits::action_executor::ActionRegistry>,
    script_env_provider: Arc<dyn runkon_flow::ScriptEnvProvider>,
    workflow_run_id: String,
    workflow_name: String,
    run_ctx: std::sync::Arc<dyn runkon_flow::traits::run_context::RunContext>,
    extra_plugin_dirs: Vec<String>,
    model: Option<String>,
    exec_config: runkon_flow::types::WorkflowExecConfig,
    inputs: HashMap<String, String>,
    parent_run_id: String,
    depth: u32,
    target_label: Option<String>,
    default_bot_name: Option<String>,
    triggered_by_hook: bool,
    #[allow(clippy::type_complexity)]
    schema_resolver: Arc<
        dyn Fn(&str) -> runkon_flow::engine_error::Result<runkon_flow::output_schema::OutputSchema>
            + Send
            + Sync,
    >,
    child_runner: Arc<dyn runkon_flow::engine::ChildWorkflowRunner>,
    registry: Arc<runkon_flow::ItemProviderRegistry>,
    event_sinks: Arc<[Arc<dyn runkon_flow::EventSink>]>,
}

/// Build a fresh [`runkon_flow::engine::ExecutionState`] from the variable arguments,
/// filling in all zero-initialised metric and runtime fields in one place so the
/// execute and resume paths cannot diverge silently.
fn build_rk_execution_state(args: RkStateArgs) -> runkon_flow::engine::ExecutionState {
    runkon_flow::engine::ExecutionState {
        persistence: args.persistence,
        action_registry: args.action_registry,
        script_env_provider: args.script_env_provider,
        workflow_run_id: args.workflow_run_id,
        workflow_name: args.workflow_name,
        run_ctx: args.run_ctx,
        extra_plugin_dirs: args.extra_plugin_dirs,
        model: args.model,
        exec_config: args.exec_config,
        inputs: args.inputs,
        parent_run_id: args.parent_run_id,
        depth: args.depth,
        target_label: args.target_label,
        step_results: HashMap::new(),
        contexts: Vec::new(),
        position: 0,
        all_succeeded: true,
        has_llm_metrics: false,
        total_cost: 0.0,
        total_turns: 0,
        total_duration_ms: 0,
        total_input_tokens: 0,
        total_output_tokens: 0,
        total_cache_read_input_tokens: 0,
        total_cache_creation_input_tokens: 0,
        last_gate_feedback: None,
        gate_feedback_by_gate: Default::default(),
        block_output: None,
        block_with: Vec::new(),
        resume_ctx: None,
        default_as_identity: args.default_bot_name,
        triggered_by_hook: args.triggered_by_hook,
        schema_resolver: Some(args.schema_resolver),
        child_runner: Some(args.child_runner),
        last_heartbeat_at: runkon_flow::engine::ExecutionState::new_heartbeat(),
        registry: args.registry,
        event_sinks: args.event_sinks,
        cancellation: runkon_flow::CancellationToken::new(),
        current_execution_id: Arc::new(std::sync::Mutex::new(None)),
        owner_token: None,
        lease_generation: None,
        // The engine replaces this with its own gate resolver registry.
        gate_resolvers: Default::default(),
        // The engine fills in its pool store, if the run has one ([`run_pool_store`]).
        pools: Default::default(),
    }
}

/// Start a `FlowEngineBuilder` with every gate resolver a run accepts.
///
/// Every gate type a run accepts is registered here, and `workflow validate`
/// builds its engine through the same function, so a type missing here fails
/// validation too (#3284).
#[allow(clippy::too_many_arguments)]
fn flow_engine_builder_with_gates(
    persistence: &Arc<dyn runkon_flow::traits::persistence::WorkflowPersistence>,
    event_sinks: &Arc<[Arc<dyn runkon_flow::EventSink>]>,
    working_dir: String,
    default_bot_name: Option<String>,
    config: Config,
    db: &std::path::Path,
    owner: String,
    smoke: Option<&super::SmokeStop>,
) -> runkon_flow::FlowEngineBuilder {
    use super::executors::resolvers::{
        GitHubTokenCache, HumanApprovalGateResolver, HumanGateKind, PrApprovalGateResolver,
        PrChecksGateResolver,
    };
    // In smoke mode every resolver is wrapped so a gate stops the run instead
    // of being polled for real.
    fn register<R: runkon_flow::traits::gate_resolver::GateResolver + 'static>(
        builder: runkon_flow::FlowEngineBuilder,
        resolver: R,
        smoke: Option<&super::SmokeStop>,
        db: &std::path::Path,
    ) -> runkon_flow::FlowEngineBuilder {
        match smoke {
            Some(s) => builder.gate_resolver(super::smoke::SmokeStopGateResolver::new(
                resolver,
                s.clone(),
                db.to_path_buf(),
            )),
            None => builder.gate_resolver(resolver),
        }
    }
    let token_cache = Arc::new(GitHubTokenCache::new(None, owner.clone()));
    let builder = runkon_flow::FlowEngineBuilder::new().with_event_sinks(event_sinks);
    let builder = register(
        builder,
        HumanApprovalGateResolver::new(Arc::clone(persistence), HumanGateKind::HumanApproval),
        smoke,
        db,
    );
    let builder = register(
        builder,
        HumanApprovalGateResolver::new(Arc::clone(persistence), HumanGateKind::HumanReview),
        smoke,
        db,
    );
    let builder = register(
        builder,
        PrApprovalGateResolver::new(
            working_dir.clone(),
            default_bot_name.clone(),
            Arc::clone(&token_cache),
            config.clone(),
            db.to_path_buf(),
            owner.clone(),
        ),
        smoke,
        db,
    );
    register(
        builder,
        PrChecksGateResolver::new(
            working_dir,
            default_bot_name,
            token_cache,
            config,
            db.to_path_buf(),
            owner,
        ),
        smoke,
        db,
    )
}

/// End the agent run driving a smoke run that stopped on purpose as `cancelled`
/// with the smoke reason, not `failed` or left `running`. Shared by the error and
/// success paths of `execute_workflow_standalone`.
fn cancel_smoke_driver(agent_mgr: &AgentManager, parent_run_id: &str, reason: &str) {
    if let Err(e) = super::smoke::cancel_driver(agent_mgr, parent_run_id, reason) {
        tracing::warn!("{e}");
    }
}

/// The reason to record on the driving agent run when the engine cancelled the run,
/// read from [`runkon_flow::RunCancellationCause`]. `None` when there is no cause, or
/// when the lease was lost: the run's new owner decides its fate, so this host must
/// not record a cancel.
fn cancellation_reason_text(result: &WorkflowResult, workflow_name: &str) -> Option<String> {
    use runkon_flow::cancellation_reason::CancellationReason as R;
    let cause = result
        .extensions
        .get::<runkon_flow::RunCancellationCause>()?;
    let text = match &cause.reason {
        R::LeaseLost => return None,
        R::UserRequested(Some(msg)) => msg.clone(),
        R::UserRequested(None) => format!("Workflow '{workflow_name}' cancelled"),
        R::Timeout => format!("Workflow '{workflow_name}' cancelled: timed out"),
        R::FailFast => format!("Workflow '{workflow_name}' cancelled: fail-fast"),
        R::ParentCancelled => format!("Workflow '{workflow_name}' cancelled: parent cancelled"),
        R::EngineShutdown => format!("Workflow '{workflow_name}' cancelled: engine shutdown"),
    };
    Some(text)
}

/// End the agent run driving a workflow run once the engine returns: `completed`
/// when every step succeeded, `cancelled` for a smoke stop, a deliberate stop
/// (`RunStopCause`, #3747) or an engine cancel (see [`cancellation_reason_text`]),
/// `failed` otherwise.
fn finalize_driver(
    agent_mgr: &AgentManager,
    parent_run_id: &str,
    workflow_name: &str,
    rk_result: &WorkflowResult,
    smoke_stop: Option<&super::SmokeStopPoint>,
) {
    let summary = format!("Workflow '{}' completed", workflow_name);
    if rk_result.all_succeeded {
        let metrics = rk_result.extensions.get::<crate::workflow::LlmRunMetrics>();
        let total_cost_usd = metrics.as_ref().and_then(|m| m.total_cost_usd);
        let total_turns = metrics.as_ref().and_then(|m| m.total_turns);
        let total_input_tokens = metrics.as_ref().and_then(|m| m.total_input_tokens);
        let total_output_tokens = metrics.as_ref().and_then(|m| m.total_output_tokens);
        let total_cache_read = metrics
            .as_ref()
            .and_then(|m| m.total_cache_read_input_tokens);
        let total_cache_create = metrics
            .as_ref()
            .and_then(|m| m.total_cache_creation_input_tokens);
        if let Err(e) = agent_mgr.update_run_completed(
            parent_run_id,
            None,
            Some(&summary),
            total_cost_usd,
            total_turns,
            Some(rk_result.total_duration_ms),
            total_input_tokens,
            total_output_tokens,
            total_cache_read,
            total_cache_create,
        ) {
            tracing::warn!("Failed to mark parent run {parent_run_id} completed: {e}");
        }
    } else if let Some(point) = smoke_stop {
        // A smoke stopped on purpose: the run didn't fail.
        cancel_smoke_driver(agent_mgr, parent_run_id, &point.reason());
    } else if let Some(cause) = rk_result.extensions.get::<runkon_flow::RunStopCause>() {
        // The run stopped on purpose (#3747). agent_runs has no `stopped` status, and
        // `failed` would count a deliberate stop as a failure, so the driving agent run
        // is cancelled with the reason.
        let reason = format!("Workflow '{workflow_name}' stopped: {}", cause.reason);
        if let Err(e) = agent_mgr.update_run_cancelled_with_reason(parent_run_id, &reason) {
            tracing::warn!("Failed to mark parent run {parent_run_id} cancelled: {e}");
        }
    } else if let Some(reason) = cancellation_reason_text(rk_result, workflow_name) {
        // The engine cancelled the run (user cancel, timeout, ...): the driving
        // agent run is cancelled, not failed.
        if let Err(e) = agent_mgr.update_run_cancelled_with_reason(parent_run_id, &reason) {
            tracing::warn!("Failed to mark parent run {parent_run_id} cancelled: {e}");
        }
    } else if let Err(e) = agent_mgr.update_run_failed(
        parent_run_id,
        &format!("Workflow '{}' failed", workflow_name),
    ) {
        tracing::warn!("Failed to mark parent run {parent_run_id} failed: {e}");
    }
}

/// The pool store of a run that takes places, or `None` for any other. A run with a pool assigned
/// (#4086) names it for its agent steps. A queue's run also can say with
/// [`NO_AGENT_POOL`](runkon_flow::types::NO_AGENT_POOL) that they use none, as a merge does, and
/// so does a run started outside the queue with no assignment whose script steps take places
/// (#4416). Both open the store, because a step can name a pool of its own (`resource`). So does a place the run
/// brings, or one it gives back at its gates. A child run uses its parent's store ([`ParentRun`]).
///
/// The queue's runner recorded the pools' sizes in the database. `queue` sizes a pool that a repo
/// named and the runner didn't know.
fn run_pool_store(
    db: &std::path::Path,
    exec_config: &runkon_flow::types::WorkflowExecConfig,
    queue: &crate::config::QueueConfig,
) -> Result<Option<crate::queue::runkon::pool_store::RunPoolStore>> {
    if exec_config.agent_pool.is_none()
        && exec_config.start_place.is_none()
        && exec_config.gate_place.is_none()
    {
        return Ok(None);
    }
    crate::queue::runkon::pool_store::RunPoolStore::open(db, queue)
        .map(Some)
        .map_err(|e| ConductorError::Workflow(format!("opening the pool store: {e}")))
}

/// Which steps of a run tree take places.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunPlaces {
    /// A queued run: every step takes the place its resource names.
    Queue,
    /// Started outside the queue: its agent steps take places only in the pool it is assigned to,
    /// and its script steps take none (a run assigned to `none`, or created before 0.45.1).
    OutsideAgentsOnly,
    /// Started outside the queue: its agent steps as above, and its script steps take the places a
    /// queued run's take (#4416).
    OutsideAll,
}

/// How a run tree takes its places.
struct TreePools {
    store: Option<Arc<dyn runkon_pool::PoolStore>>,
    places: RunPlaces,
}

/// The pools of the run `run_id`: its parent's, or for a root the ones `exec_config` names. A root
/// started outside the queue has its pool on its row, also when it is resumed, and that is filled
/// in here.
///
/// In a tree started outside the queue the agent steps take places only in the pool it is
/// assigned to, at the queue's runs' head ([`OUTSIDE_PRIORITY`]); without an assignment they take
/// none. Its script steps take the same places a queued run's take (#4416): the workflow file's
/// `resource`, then the repo's `[step_pools]`, then the base's `compute` and `external` steps.
/// A tree assigned to `none`, or created before the upgrade, has every step resource of `def`
/// cleared instead, so only its agent steps take places, as before
/// ([`crate::workflow::takes_script_places`]).
///
/// A root that takes places also gets the repo's `[queue] give_back_slot_after` (#4152), read
/// from `working_dir` and `repo_path` at each start and resume. A child keeps the setting of its
/// parent's exec config.
///
/// [`OUTSIDE_PRIORITY`]: crate::queue::outside::OUTSIDE_PRIORITY
#[allow(clippy::too_many_arguments)]
fn tree_pools(
    shared_conn: &Arc<std::sync::Mutex<Connection>>,
    db: &std::path::Path,
    run_id: &str,
    parent: Option<&ParentRun<'_>>,
    def: &mut WorkflowDef,
    exec_config: &mut runkon_flow::types::WorkflowExecConfig,
    config: &Config,
    bin_dir: Option<&std::path::Path>,
    working_dir: &std::path::Path,
    repo_path: &std::path::Path,
) -> Result<TreePools> {
    if let Some(parent) = parent {
        clear_outside_resources(def, parent.places);
        // A new child's exec config is a copy of its parent's; a resumed one's is built afresh.
        if exec_config.long_tool_calls.is_none() {
            exec_config.long_tool_calls = parent.ctx.exec_config.long_tool_calls;
        }
        return Ok(TreePools {
            store: parent.pools.clone(),
            places: parent.places,
        });
    }
    // Held until the store is open.
    let conn = lock_shared(shared_conn)?;
    let place = crate::workflow::get_run_place(&conn, run_id)?;
    let outside = place.is_outside();
    let places = if !outside {
        RunPlaces::Queue
    } else if crate::workflow::takes_script_places(&conn, run_id)? {
        RunPlaces::OutsideAll
    } else {
        RunPlaces::OutsideAgentsOnly
    };
    clear_outside_resources(def, places);
    if outside {
        exec_config.agent_pool = match (place.pool, places) {
            (Some(pool), _) => Some(pool),
            // The store opens for the script steps, and the agent steps take no place.
            (None, RunPlaces::OutsideAll) => {
                Some(runkon_pool::PoolKey::new(runkon_flow::types::NO_AGENT_POOL))
            }
            (None, _) => None,
        };
        // The device suites of a base branch (#4491) stand behind the steps already in line.
        exec_config.pool_priority = crate::queue::outside::priority_of_root(&conn, run_id);
    }
    let store = run_pool_store(db, exec_config, &config.queue)?;
    if store.is_some() && exec_config.long_tool_calls.is_none() {
        exec_config.long_tool_calls = Some(run_long_tool_calls(working_dir, repo_path, run_id));
    }
    Ok(TreePools {
        store: store.map(|store| -> Arc<dyn runkon_pool::PoolStore> {
            if outside {
                Arc::new(store.of_outside_run(bin_dir))
            } else {
                Arc::new(store)
            }
        }),
        places,
    })
}

/// Clear the step resources of `def` that a run tree started outside the queue doesn't take:
/// every one when its script steps take no place, else those of the agent steps.
fn clear_outside_resources(def: &mut WorkflowDef, places: RunPlaces) {
    match places {
        RunPlaces::Queue => {}
        RunPlaces::OutsideAgentsOnly => crate::pipeline::clear_step_resources(def),
        RunPlaces::OutsideAll => crate::pipeline::clear_agent_step_resources(def),
    }
}

/// Whether the agent steps of the root run `run_id` give their place back during long tool
/// calls: the repo's `[queue] give_back_slot_after`. A file that can't be read keeps the places:
/// a new run already stopped on a bad file, so this is one that went bad since (#4152).
fn run_long_tool_calls(
    working_dir: &std::path::Path,
    repo_path: &std::path::Path,
    run_id: &str,
) -> runkon_flow::LongToolCalls {
    crate::pipeline::long_tool_calls(working_dir, repo_path).unwrap_or_else(|e| {
        tracing::warn!(
            run_id,
            "reading [queue] give_back_slot_after: {e}; keeping the agent's place during tool calls"
        );
        runkon_flow::LongToolCalls::Hold
    })
}

/// What the assignment of a new run started outside the queue says.
enum OutsidePool {
    /// No assignment but the built-in one: its agent steps take no place.
    Unassigned,
    /// Its agent steps take their places in this pool.
    Pool(runkon_pool::PoolKey),
    /// It is assigned to `none`: it takes no place, for its agent steps or its script steps.
    NoPool,
}

/// The pool of a new run started outside the queue.
fn outside_pool(
    conn: &Connection,
    params: &WorkflowExecStandalone,
    workflow: &str,
    repo_id: Option<&str>,
) -> Result<OutsidePool> {
    let repo_id = match (repo_id, params.github_repo.as_deref()) {
        (Some(id), _) => Some(id.to_string()),
        (None, Some(github)) => crate::repo::RepoManager::new(conn, &params.config)
            .find_by_github(github)?
            .map(|repo| repo.id),
        (None, None) => None,
    };
    let assignment = crate::queue::assignments::resolve(
        conn,
        &params.config.queue,
        workflow,
        repo_id.as_deref(),
        crate::queue::assignments::Runs::Outside,
        chrono::Utc::now(),
    )?;
    Ok(match assignment.key() {
        Some(pool) => OutsidePool::Pool(pool),
        None if assignment.source == crate::queue::assignments::Source::BuiltIn => {
            OutsidePool::Unassigned
        }
        None => OutsidePool::NoPool,
    })
}

/// The run that starts or resumes a child run, in the same process.
pub(crate) struct ParentRun<'a> {
    /// The engine's context for the child. It carries the places the run tree holds and its
    /// share of the root's gate place.
    pub ctx: &'a runkon_flow::engine::ChildWorkflowContext,
    /// The parent's pool store ([`run_pool_store`]).
    pub pools: Option<Arc<dyn runkon_pool::PoolStore>>,
    /// Which steps of the run tree take places ([`RunPlaces`]).
    pub places: RunPlaces,
}

/// Run `state` as a child of `parent`. `FlowEngine::run` would lose the places the parent's run
/// tree holds: the child could wait for a pool its parent holds, and keep the root's gate place
/// while it waits for a person (#4085).
fn run_as_child(
    engine: &runkon_flow::FlowEngine,
    def: &WorkflowDef,
    state: runkon_flow::engine::ExecutionState,
    parent: &runkon_flow::engine::ChildWorkflowContext,
) -> runkon_flow::engine_error::Result<WorkflowResult> {
    // `run_child` takes these from the context. The child's own differ from the parent's.
    let mut ctx = parent.clone();
    ctx.run_ctx = state.run_ctx;
    ctx.extra_plugin_dirs = state.extra_plugin_dirs;
    ctx.model = state.model;
    ctx.exec_config = state.exec_config;
    // The engine was built with the child's sinks, and adds these to them.
    ctx.event_sinks = Arc::from(Vec::new());

    let mut input = runkon_flow::ChildRunInput::new(
        state.workflow_run_id,
        state.persistence,
        state.action_registry,
        state.registry,
        state.script_env_provider,
        state.depth,
        state.cancellation,
    );
    input.child_runner = state.child_runner;
    input.schema_resolver = state.schema_resolver;
    input.as_identity = state.default_as_identity;
    input.target_label = state.target_label;
    input.triggered_by_hook = state.triggered_by_hook;
    input.inputs_override = Some(state.inputs);
    engine.run_child(def, input, &ctx)
}

/// Build a [`runkon_flow::FlowEngine`] with all gate resolvers registered.
#[allow(clippy::too_many_arguments)]
fn build_flow_engine(
    persistence: &Arc<dyn runkon_flow::traits::persistence::WorkflowPersistence>,
    event_sinks: &Arc<[Arc<dyn runkon_flow::EventSink>]>,
    working_dir: String,
    default_bot_name: Option<String>,
    config: Config,
    db: &std::path::Path,
    workflow_name: &str,
    owner: String,
    smoke: Option<&super::SmokeStop>,
    pools: Option<Arc<dyn runkon_pool::PoolStore>>,
) -> Result<runkon_flow::FlowEngine> {
    let builder = flow_engine_builder_with_gates(
        persistence,
        event_sinks,
        working_dir,
        default_bot_name,
        config,
        db,
        owner,
        smoke,
    );
    match pools {
        Some(store) => builder.pool_store(store),
        None => builder,
    }
    .build()
    .map_err(|e| {
        ConductorError::Workflow(format!("failed to build engine for '{workflow_name}': {e}"))
    })
}

/// Build the engine `workflow validate` checks definitions against.
///
/// It has the run path's gate resolvers (shared builder above), conductor's
/// catch-all action executor and the four item providers, so
/// `FlowEngine::validate` rejects what a run would reject. No resolver in it
/// is ever polled, and the in-memory database is never written.
#[cfg(test)]
pub(crate) fn build_validation_engine() -> Result<runkon_flow::FlowEngine> {
    build_validation_engine_with(None)
}

/// [`build_validation_engine`] that, given the worktree and the pinned base's roots, also
/// resolves `call workflow` children through the same layers as a run (worktree, then the
/// fallback roots), so `FlowEngine::validate` rejects a missing child.
pub(crate) fn build_validation_engine_with(
    layers: Option<(&str, &runkon_flow::lookup::FallbackRoots)>,
) -> Result<runkon_flow::FlowEngine> {
    use std::sync::Mutex;
    let wrap = |e: runkon_flow::engine_error::EngineError| {
        ConductorError::Workflow(format!("failed to build validation engine: {e}"))
    };
    let persistence: Arc<dyn runkon_flow::traits::persistence::WorkflowPersistence> =
        Arc::new(runkon_flow::persistence_memory::InMemoryWorkflowPersistence::new());
    let event_sinks: Arc<[Arc<dyn runkon_flow::EventSink>]> = Arc::from(Vec::new());
    let config = Config::default();
    let db = std::path::PathBuf::from(":memory:");
    let conn = Arc::new(Mutex::new(Connection::open_in_memory()?));
    let builder = flow_engine_builder_with_gates(
        &persistence,
        &event_sinks,
        ".".to_string(),
        None,
        config.clone(),
        &db,
        "validate".to_string(),
        None,
    )
    .action_fallback(Box::new(
        super::runkon_bridge::RkActionExecutorAdapter::new(
            config.clone(),
            Arc::clone(&conn),
            db,
            None,
        ),
    ))
    .map_err(wrap)?;
    let builder = super::runkon_bridge::with_rk_item_providers(builder, conn, &config, None);
    let builder = match layers {
        Some((working_dir, fallback)) if !working_dir.is_empty() => builder
            .workflow_dir_with_fallbacks(
                std::path::Path::new(working_dir).join(".conductor/workflows"),
                fallback,
                ".conductor/workflows",
            ),
        _ => builder,
    };
    builder.build().map_err(wrap)
}

/// Variable names conductor injects into a run's inputs: the keys set by
/// `inject_worktree_variables`, `inject_ticket_variables` and
/// `inject_repo_variables`, plus those `WorktreeRunContext` exposes. The
/// variable check in batch validation treats them as known; a test keeps the
/// list in step with the `inject_*` functions.
pub(crate) const CONDUCTOR_INJECTED_VARIABLES: &[&str] = &[
    "feature_base_branch",
    "worktree_branch",
    "pr_number",
    "ticket_id",
    "ticket_source_id",
    "ticket_source_type",
    "ticket_title",
    "ticket_body",
    "ticket_url",
    "ticket_raw_json",
    "repo_id",
    "repo_path",
    "repo_name",
    "worktree_id",
];

/// Map a [`runkon_flow::engine_error::EngineError`] to [`ConductorError`].
///
/// `phase` is a short label inserted into the error message (e.g. `"run"` or `"resume"`).
fn map_engine_error(
    e: runkon_flow::engine_error::EngineError,
    workflow_name: &str,
    phase: &str,
) -> ConductorError {
    match e {
        runkon_flow::engine_error::EngineError::Cancelled(
            runkon_flow::cancellation_reason::CancellationReason::LeaseLost,
        ) => ConductorError::WorkflowLeaseLost,
        runkon_flow::engine_error::EngineError::Cancelled(_) => ConductorError::WorkflowCancelled,
        other => ConductorError::Workflow(format!(
            "workflow '{workflow_name}' {phase} failed: {other}"
        )),
    }
}

/// Build the persistence, action-registry, and child-runner that are identical
/// between fresh execution and resume.  Call sites then layer in the parts that
/// differ (item_registry, script_env_provider, ExecutionState fields).
#[allow(clippy::too_many_arguments)]
fn build_rk_engine_components(
    config: &crate::config::Config,
    shared_conn: &Arc<std::sync::Mutex<Connection>>,
    db: &std::path::Path,
    target_label: Option<String>,
    triggered_by_hook: bool,
    runtime_override: Option<String>,
    fresh_children: super::runkon_bridge::FreshChildren,
    smoke: Option<&super::SmokeStop>,
    follower: Arc<crate::pipeline::PinFollower>,
    pools: &TreePools,
    agent_bin: Option<std::path::PathBuf>,
    branch_build: Option<std::path::PathBuf>,
) -> RkEngineComponents {
    let persistence: Arc<dyn runkon_flow::traits::persistence::WorkflowPersistence> = Arc::new(
        super::engine_store::ConductorPersistence::new(Arc::clone(shared_conn)),
    );
    let action_registry = Arc::new(match smoke {
        Some(s) => super::runkon_bridge::build_rk_smoke_action_registry(s.clone()),
        None => super::runkon_bridge::build_rk_action_registry(
            config,
            Arc::clone(shared_conn),
            db,
            runtime_override,
            agent_bin.clone(),
        ),
    });
    let child_runner: Arc<dyn runkon_flow::engine::ChildWorkflowRunner> = Arc::new(
        super::runkon_bridge::ConductorChildWorkflowRunner::new(
            db.to_path_buf(),
            config.clone(),
            Arc::clone(shared_conn),
            target_label,
            triggered_by_hook,
        )
        .with_fresh_children(fresh_children)
        .with_smoke(smoke.cloned())
        .with_pin_follower(Some(follower))
        .with_pools(pools.store.clone(), pools.places)
        .with_agent_bin(agent_bin)
        .with_branch_build(branch_build),
    );
    RkEngineComponents {
        persistence,
        action_registry,
        child_runner,
    }
}

/// The per-run values of a `WorktreeRunContext`.
struct RunContextIds {
    working_dir: String,
    repo_path: String,
    worktree_id: Option<String>,
    ticket_id: Option<String>,
    repo_id: Option<String>,
    run_id: String,
    workflow_name: String,
    parent_run_id: Option<String>,
    shutdown: Option<Arc<std::sync::atomic::AtomicBool>>,
}

/// A run's handle on its worktree's pin, starting from the base it starts or resumes with:
/// it adopts the first pin of a run that has none (#3618) and follows a newer pin its own
/// worktree sets (#3663). Every run gets one.
fn new_pin_follower(
    pipeline: &crate::pipeline::RunPipeline,
    working_dir: &str,
    repo_path: &str,
    db: &std::path::Path,
    run_id: &str,
) -> Arc<crate::pipeline::PinFollower> {
    Arc::new(crate::pipeline::PinFollower::new(
        working_dir,
        repo_path,
        db,
        run_id,
        pipeline.base_version().map(str::to_owned),
    ))
}

/// The run context of a start or resume: the pipeline's fallback roots and script endings,
/// plus the run's pin follower.
fn build_run_context(
    pipeline: &crate::pipeline::RunPipeline,
    follower: Arc<crate::pipeline::PinFollower>,
    ids: RunContextIds,
) -> Arc<dyn runkon_flow::traits::run_context::RunContext> {
    let ctx = super::run_context::WorktreeRunContext::new(
        ids.working_dir,
        ids.repo_path,
        ids.worktree_id,
        ids.ticket_id,
        ids.repo_id,
        ids.run_id,
        ids.workflow_name,
        ids.parent_run_id,
        ids.shutdown,
    )
    .with_fallback_roots(pipeline.fallback.clone())
    .with_script_extensions(pipeline.script_extensions.clone())
    .with_pin_follower(follower);
    Arc::new(ctx)
}

/// Build a schema resolver closure for the given workflow name.
///
/// The caller closes over `working_dir` and `repo_path` so the returned
/// closure takes only the schema name — the engine does not need to know
/// about host-specific paths.
#[allow(clippy::type_complexity)]
fn make_schema_resolver(
    workflow_name: String,
    working_dir: String,
    repo_path: String,
    run_ctx: Arc<dyn runkon_flow::traits::run_context::RunContext>,
    follower: Arc<crate::pipeline::PinFollower>,
) -> Arc<
    dyn Fn(&str) -> runkon_flow::engine_error::Result<runkon_flow::output_schema::OutputSchema>
        + Send
        + Sync,
> {
    Arc::new(move |name| {
        let schema_ref = crate::schema_config::SchemaRef::from_str_value(name);
        crate::schema_config::load_schema_layered(
            &working_dir,
            &repo_path,
            &schema_ref,
            Some(&workflow_name),
            // Per lookup, so a base the run moves to after it started is searched (#3618,
            // #3663).
            run_ctx.fallback_roots(),
        )
        .map_err(|e| runkon_flow::engine_error::EngineError::Workflow(follower.annotate_miss(e)))
    })
}

/// Run the usage admission check for a top-level start or resume (#3491).
///
/// `Skip` never checks; `Admitted` reuses a decision the host already made;
/// `Check` decides here and returns the refusal as
/// [`ConductorError::UsageAdmissionRefused`].
fn usage_admission_for(
    conn: &Connection,
    config: &crate::config::Config,
    mode: &crate::workflow::UsageAdmission,
    workflow: &WorkflowDef,
    repo_id: Option<&str>,
    repo_path: &str,
    working_dir: &str,
) -> Result<Option<crate::usage::admission::AdmissionDecision>> {
    usage_admission_for_at(
        conn,
        config,
        mode,
        workflow,
        repo_id,
        repo_path,
        working_dir,
        chrono::Utc::now(),
    )
}

/// [`usage_admission_for`] at `now`.
#[allow(clippy::too_many_arguments)]
fn usage_admission_for_at(
    conn: &Connection,
    config: &crate::config::Config,
    mode: &crate::workflow::UsageAdmission,
    workflow: &WorkflowDef,
    repo_id: Option<&str>,
    repo_path: &str,
    working_dir: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Option<crate::usage::admission::AdmissionDecision>> {
    use crate::usage::admission;
    match mode {
        crate::workflow::UsageAdmission::Skip => Ok(None),
        crate::workflow::UsageAdmission::Admitted(d) => Ok(Some((**d).clone())),
        crate::workflow::UsageAdmission::Check { force } => admission::admit_workflow_at(
            conn,
            config,
            workflow,
            repo_id,
            repo_path,
            working_dir,
            *force,
            now,
        )
        .map(Some),
    }
}

/// What a run needs once its row exists, before its engine is built: the part
/// [`execute_workflow_standalone`] and [`drive_pending_run`] share.
struct RunSetup {
    wf_run_id: String,
    parent_run_id: String,
    /// The run's inputs, with the ticket, repo and worktree variables.
    inputs: HashMap<String, String>,
    repo_id: Option<String>,
    snapshot_json: String,
    repo_owner: String,
    ticket_id: Option<String>,
}

/// The database a run started with `params` lives in.
fn exec_db_path(params: &WorkflowExecStandalone) -> std::path::PathBuf {
    params
        .db_path
        .clone()
        .unwrap_or_else(crate::config::db_path)
}

/// Resolve the pipeline once for the whole run: the pinned base its files come from, fetched on
/// first use. A child run gets its parent's. Done before the database lock is taken, so a
/// download never holds the shared connection.
fn exec_pipeline(params: &WorkflowExecStandalone) -> Result<crate::pipeline::RunPipeline> {
    match &params.pipeline {
        Some(p) => Ok(p.clone()),
        None => crate::pipeline::RunPipeline::resolve(
            std::path::Path::new(&params.working_dir),
            std::path::Path::new(&params.repo_path),
            crate::pipeline::FetchPolicy::FetchIfMissing,
        ),
    }
}

/// Execute a workflow in a self-contained manner using `runkon_flow::FlowEngine::run()`.
///
/// Opens its own database connection and builds all bridge adapters so the
/// caller does not need to share a `&Connection` or know about internal engine
/// types.  Designed for use in background threads (TUI, web, CLI sub-commands).
pub fn execute_workflow_standalone(params: &WorkflowExecStandalone) -> Result<WorkflowResult> {
    execute_workflow(params, None)
}

/// [`execute_workflow_standalone`] for a child run of `parent`.
pub(crate) fn execute_child_workflow(
    params: &WorkflowExecStandalone,
    parent: &ParentRun<'_>,
) -> Result<WorkflowResult> {
    execute_workflow(params, Some(parent))
}

fn execute_workflow(
    params: &WorkflowExecStandalone,
    parent: Option<&ParentRun<'_>>,
) -> Result<WorkflowResult> {
    let db = exec_db_path(params);
    let shared_conn = Arc::new(std::sync::Mutex::new(crate::db::open_database(&db)?));
    let pipeline = exec_pipeline(params)?;

    // Setup phase — acquire lock once, do all pre-run work, release.
    let setup = {
        let guard = lock_shared(&shared_conn)?;
        let setup = create_run(&guard, params, &pipeline, &mut None)?;
        // `running` and the start's grace lease in one statement, so that no reaper sees the
        // run running with no lease (#4441). The run was just created `pending`, with no owner.
        if !crate::workflow::claim_pending_run(&guard, &setup.wf_run_id)? {
            return Err(ConductorError::Workflow(format!(
                "workflow run {} was taken before it could start",
                setup.wf_run_id
            )));
        }
        setup
    };
    // Held until the engine owns the run, however long building it takes (#4441).
    let _start_lease = StartLease::hold(&db, &setup.wf_run_id);
    run_engine(params, None, parent, &db, &shared_conn, pipeline, setup)
}

/// Create the run `params` describes and leave it `pending`, with no engine (#4020): a queue
/// records the run's id before the process that drives it exists, so a crash in between leaves a
/// run that can still be started and never a second one. [`drive_pending_run`] starts it.
///
/// Every check of a start is made here, usage admission included. A failure leaves no run
/// behind that could still start: one whose row was already written is marked failed.
pub fn create_pending_run(params: &WorkflowExecStandalone) -> Result<String> {
    let conn = crate::db::open_database(&exec_db_path(params))?;
    let pipeline = exec_pipeline(params)?;
    let mut created = None;
    create_run(&conn, params, &pipeline, &mut created)
        .map(|setup| setup.wf_run_id)
        .inspect_err(|e| {
            let Some(run_id) = created else { return };
            if let Err(e) = crate::workflow::fail_workflow_run(&conn, &run_id, &e.to_string()) {
                tracing::warn!("failed to end the half-created run {run_id}: {e}");
            }
        })
}

/// Drive the run that [`create_pending_run`] made, in this process, with the place and pool
/// `pending.start` carries. `None`, with nothing done, when the run isn't waiting for an engine
/// any more: another process started it, or it was cancelled. So starting one run twice is
/// harmless.
///
/// Everything else comes from the run's row, as for a resume. Admission and the active-run guard
/// aren't repeated: the run passed them when it was created.
pub fn drive_pending_run(pending: &PendingRunStart) -> Result<Option<WorkflowResult>> {
    let run_id = pending.run_id.as_str();
    let config = &pending.config;
    let db = pending
        .db_path
        .clone()
        .unwrap_or_else(crate::config::db_path);
    let shared_conn = Arc::new(std::sync::Mutex::new(crate::db::open_database(&db)?));
    let (params, setup, recorded) = {
        let guard = lock_shared(&shared_conn)?;
        let run = crate::workflow::get_workflow_run(&guard, run_id)?.ok_or_else(|| {
            ConductorError::WorkflowRunNotFound {
                id: run_id.to_string(),
            }
        })?;
        let recorded = crate::workflow::get_workflow_run_pipeline(&guard, run_id)?;
        let (mut params, setup) = pending_run_setup(&guard, config, &run)?;
        params.db_path = Some(db.clone());
        params.conductor_bin_dir = pending.conductor_bin_dir.clone();
        params.branch_build = pending.branch_build.clone();
        (params, setup, recorded)
    };
    // The base the run recorded when it was created, not what `pipeline.toml` pins by now.
    let pipeline = crate::pipeline::RunPipeline::from_recorded_row(
        recorded.as_ref(),
        std::path::Path::new(&params.working_dir),
        std::path::Path::new(&params.repo_path),
        crate::pipeline::FetchPolicy::FetchIfMissing,
    )?;
    // Last, so a failure before it leaves the run pending and startable.
    let claimed = {
        let guard = lock_shared(&shared_conn)?;
        crate::workflow::claim_pending_run(&guard, run_id)?
    };
    if !claimed {
        tracing::info!("run {run_id} is no longer pending; leaving it to its owner");
        return Ok(None);
    }
    // Held until the engine owns the run, however long building it takes (#4441).
    let _start_lease = StartLease::hold(&db, run_id);
    run_engine(
        &params,
        Some(&pending.start),
        None,
        &db,
        &shared_conn,
        pipeline,
        setup,
    )
    .map(Some)
}

/// The parameters and [`RunSetup`] of a run whose row was written earlier.
fn pending_run_setup(
    conn: &Connection,
    config: &Config,
    run: &crate::workflow::ConductorWorkflowRun,
) -> Result<(WorkflowExecStandalone, RunSetup)> {
    let cant_start = |why: &str| {
        ConductorError::Workflow(format!("workflow run '{}' can't be started: {why}", run.id))
    };
    let snapshot_json = run
        .definition_snapshot
        .clone()
        .ok_or_else(|| cant_start("it has no definition snapshot"))?;
    let repo_id = run
        .repo_id
        .as_deref()
        .ok_or_else(|| cant_start("it has no registered repo"))?;
    let repo = crate::repo::RepoManager::new(conn, config).get_by_id(repo_id)?;
    let working_dir = match run.worktree_id.as_deref() {
        Some(id) => WorktreeManager::new(conn, config).get_by_id(id)?.path,
        None => repo.local_path.clone(),
    };
    let params = WorkflowExecStandalone {
        worktree_id: run.worktree_id.clone(),
        ticket_id: run.ticket_id.clone(),
        repo_id: run.repo_id.clone(),
        target_label: run.target_label.clone(),
        default_bot_name: run.default_bot_name.clone(),
        ..WorkflowExecStandalone::new(
            config.clone(),
            deserialize_workflow_snapshot(&snapshot_json)?,
            working_dir,
            repo.local_path.clone(),
            runkon_flow::types::WorkflowExecConfig {
                dry_run: run.dry_run,
                ..Default::default()
            },
        )
    };
    let setup = RunSetup {
        wf_run_id: run.id.clone(),
        parent_run_id: run.parent_run_id.clone(),
        inputs: run.inputs.clone(),
        repo_id: run.repo_id.clone(),
        snapshot_json,
        repo_owner: crate::github::parse_github_remote(&repo.remote_url)
            .map(|(owner, _)| owner)
            .unwrap_or_default(),
        ticket_id: run.ticket_id.clone(),
    };
    Ok((params, setup))
}

/// Check that the run `params` describes may start, and write its row and everything recorded
/// on it. The run is left `pending`. `created` gets its id as soon as the row exists, for a
/// caller that cleans up after an error.
fn create_run(
    conn: &Connection,
    params: &WorkflowExecStandalone,
    pipeline: &crate::pipeline::RunPipeline,
    created: &mut Option<String>,
) -> Result<RunSetup> {
    let config = &params.config;
    // The repo's `[step_pools]` (#4094), over the base's `compute` defaults (#4189), go into the
    // snapshot, which the engine, the resumes and every later read of the run use. A run started
    // outside the queue takes them too (#4416), unless it is assigned to `none` or was created
    // before the upgrade: those have them cleared again when they start ([`tree_pools`]).
    let resources = crate::pipeline::effective_step_resources(
        std::path::Path::new(&params.working_dir),
        std::path::Path::new(&params.repo_path),
    )?;
    let with_resources = (!resources.is_empty()).then(|| {
        let mut def = params.workflow.clone();
        crate::pipeline::apply_step_resources(&mut def, &resources);
        def
    });
    let workflow = with_resources.as_ref().unwrap_or(&params.workflow);

    let agent_mgr = AgentManager::new(conn);

    // Validate agents, snippets, and schemas referenced by this workflow.
    validate_workflow_resources(
        workflow,
        &params.working_dir,
        &params.repo_path,
        &params.extra_plugin_dirs,
        &pipeline.fallback,
    )?;

    // The worktree the run targets, fetched once and reused for the ticket
    // fill, the ticket resolution and the variable injection below.
    let fetched_worktree: Option<crate::worktree::Worktree> = match &params.worktree_id {
        Some(wt_id) => Some(crate::worktree::WorktreeManager::new(conn, config).get_by_id(wt_id)?),
        None => None,
    };

    // Fill the run's ticket, declared defaults and check required inputs
    // before any DB row exists, so every launcher (MCP, CLI, web, TUI) gets
    // the same inputs.
    let mut defaulted_inputs = params.inputs.clone();
    fill_ticket_id_input(
        workflow,
        &mut defaulted_inputs,
        bound_ticket_id(params.ticket_id.as_deref(), fetched_worktree.as_ref()),
    );
    apply_workflow_input_defaults(workflow, &mut defaulted_inputs)?;
    check_declared_inputs_resolved(workflow, &defaulted_inputs)?;

    // Snapshot the definition.
    let snapshot_json = serde_json::to_string(workflow).map_err(|e| {
        ConductorError::Workflow(format!("Failed to serialize workflow definition: {e}"))
    })?;

    // Guard active runs at depth 0 only — child workflows (depth > 0) run
    // concurrently with their parent and must not trigger this check.
    // A smoke run never runs an agent and cancels only itself, so it is
    // allowed beside the worktree's active run.
    if params.depth == 0 && params.smoke.is_none() {
        if let Some(ref wt_id) = params.worktree_id {
            guard_active_run(conn, wt_id, params.force)?;
        }
    }

    // The repo the run targets: derived from the worktree when not
    // explicitly provided.
    let effective_repo_id: Option<String> = params
        .repo_id
        .clone()
        .or_else(|| fetched_worktree.as_ref().map(|wt| wt.repo_id.clone()));
    let fetched_repo = match effective_repo_id {
        Some(ref rid) => Some(crate::repo::RepoManager::new(conn, config).get_by_id(rid)?),
        None => None,
    };

    // The run's ticket (#3711): the caller's, else the worktree's linked one,
    // else the `ticket_id` input. Before admission and before any row exists,
    // so an unknown ticket fails the run at start with nothing left behind.
    let run_ticket = resolve_run_ticket(
        conn,
        params.ticket_id.as_deref(),
        fetched_worktree.as_ref(),
        fetched_repo.as_ref(),
        &defaulted_inputs,
        params.exec_config.dry_run || params.smoke.is_some(),
    )?;
    let run_ticket_id: Option<String> = run_ticket.as_ref().map(|rt| rt.ticket.id.clone());

    let top_level_real_run =
        params.depth == 0 && params.smoke.is_none() && !params.exec_config.dry_run;

    // Another repo's ticket (#3781). Child runs are exempt, so a `foreach` over
    // another repo's tickets keeps working.
    if top_level_real_run {
        if let Some(ref repo) = fetched_repo {
            refuse_foreign_ticket(conn, workflow, repo, run_ticket.as_ref(), &defaulted_inputs)?;
        }
        // An input naming another ticket than the one the run is bound to (#3953).
        if let Some(rt) = run_ticket.as_ref().filter(|rt| !rt.from_input) {
            refuse_mismatched_ticket_input(
                conn,
                fetched_repo.as_ref(),
                &rt.ticket,
                fetched_worktree.as_ref(),
                &defaulted_inputs,
            )?;
        }
    }

    // Usage admission (#3491): before any row exists, so a refusal leaves
    // nothing behind. Top-level, non-smoke, non-dry runs only.
    let usage_decision: Option<crate::usage::admission::AdmissionDecision> = if top_level_real_run {
        usage_admission_for(
            conn,
            config,
            &params.usage_admission,
            workflow,
            effective_repo_id.as_deref(),
            &params.repo_path,
            &params.working_dir,
        )?
    } else {
        None
    };

    // Link an unlinked worktree to the run's ticket (#3711), so later runs and
    // `conductor` commands see it too. Top-level real runs only, after admission
    // passed; a failure only warns, since the run gets its ticket variables anyway.
    if top_level_real_run {
        if let (Some(rt), Some(wt)) = (run_ticket.as_ref(), fetched_worktree.as_ref()) {
            if wt.ticket_id.is_none() && rt.ticket.repo_id == wt.repo_id {
                match crate::tickets::TicketSyncer::new(conn)
                    .link_to_worktree(&rt.ticket.id, &wt.id)
                {
                    Ok(()) => tracing::info!(
                        "Linked worktree '{}' to ticket {} ({} #{})",
                        wt.slug,
                        rt.ticket.id,
                        rt.ticket.source_type,
                        rt.ticket.source_id
                    ),
                    Err(e) => tracing::warn!(
                        "Could not link worktree '{}' to ticket {}: {e}; the run continues \
                         with the ticket's variables",
                        wt.slug,
                        rt.ticket.id
                    ),
                }
            }
        }
    }

    // Refresh the run's ticket from its source (#3883), so a run started after the
    // issue was edited gets the edited text in its `ticket_*` inputs. Top-level real
    // runs only, after admission passed; children read the row this updates. A
    // failure keeps the stored copy and warns.
    let run_ticket = if top_level_real_run {
        run_ticket.map(|rt| RunTicket {
            ticket: refresh_and_log_run_ticket(conn, rt.ticket, |ts, id| ts.fetch_one(id)),
            from_input: rt.from_input,
        })
    } else {
        run_ticket
    };

    // Create parent agent run.
    let parent_prompt = format!("Workflow: {} — {}", workflow.name, workflow.description);
    let parent_run = agent_mgr.create_run(
        params.worktree_id.as_deref(),
        &parent_prompt,
        params.model.as_deref(),
    )?;

    let trigger_str = if params.triggered_by_hook {
        "hook".to_string()
    } else {
        workflow.trigger.to_string()
    };

    let wf_run = crate::workflow::create_workflow_run_with_targets(
        conn,
        &workflow.name,
        params.worktree_id.as_deref(),
        run_ticket_id.as_deref(),
        effective_repo_id.as_deref(),
        &parent_run.id,
        params.exec_config.dry_run || params.smoke.is_some(),
        &trigger_str,
        Some(&snapshot_json),
        params.parent_workflow_run_id.as_deref(),
        params.target_label.as_deref(),
    )?;

    *created = Some(wf_run.id.clone());

    // Record the pipeline base the run resolved; children and resumes rebuild from it.
    crate::workflow::set_workflow_run_pipeline(conn, &wf_run.id, pipeline)?;

    // The pool the run takes its places in, which it keeps (#4086). The queue stores its own
    // run's once this returns: it knows which pool the item has its place in.
    // A run started outside the queue also marks from which run on their script steps take
    // places (#4416): one created before this kept no mark, and keeps taking none.
    if top_level_real_run {
        use crate::queue::assignments::Runs;
        match params.started_by {
            Runs::Queue => crate::workflow::set_run_place(conn, &wf_run.id, Runs::Queue, None)?,
            Runs::Outside => {
                crate::workflow::mark_script_places_since(conn, &wf_run.id)?;
                match outside_pool(conn, params, &workflow.name, effective_repo_id.as_deref())? {
                    OutsidePool::Unassigned => {
                        crate::workflow::set_run_place(conn, &wf_run.id, Runs::Outside, None)?
                    }
                    OutsidePool::Pool(pool) => crate::workflow::set_run_place(
                        conn,
                        &wf_run.id,
                        Runs::Outside,
                        Some(&pool),
                    )?,
                    OutsidePool::NoPool => {
                        crate::workflow::set_outside_run_without_pool(conn, &wf_run.id)?
                    }
                }
            }
        }
    }

    // Write child run ID back to parent step immediately so TUI can drill in while running.
    if let Some(ref step_id) = params.parent_step_id {
        crate::workflow::update_step_child_run_id(conn, step_id, &wf_run.id)?;
    }

    // Notify any waiting caller of the freshly-created run ID.
    if let Some(pair) = &params.run_id_notify {
        let (lock, cvar) = pair.as_ref();
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(wf_run.id.clone());
        cvar.notify_one();
    }

    // Persist default_bot_name so it can be restored on resume.
    if let Some(ref bot_name) = params.default_bot_name {
        crate::workflow::set_workflow_run_default_bot_name(conn, &wf_run.id, bot_name)?;
    }

    if let Some(ref d) = usage_decision {
        crate::usage::admission::set_run_admission(conn, &wf_run.id, d)?;
    }

    // Persist loop iteration number for sub-workflow runs.
    if params.iteration > 0 {
        crate::workflow::set_workflow_run_iteration(conn, &wf_run.id, params.iteration as i64)?;
    }

    // Build merged inputs, injecting ticket/repo/worktree variables.
    let mut merged_inputs = defaulted_inputs;
    if let Some(ref rt) = run_ticket {
        // A `ticket_id` input that names the run's ticket by issue number or `#N`
        // becomes its ULID, as on a linked worktree, so `{{ticket_id}}` (and the
        // child runs it is passed to) see the same value either way. An input
        // naming a different ticket than the caller's or the link refuses a top-level
        // real run (#3953); a child run, dry run or smoke leaves it as is.
        if let Some(v) = merged_inputs.get_mut("ticket_id") {
            if rt.from_input || input_names_ticket(v, &rt.ticket, fetched_repo.as_ref()) {
                *v = rt.ticket.id.clone();
            }
        }
        inject_ticket_variables(&rt.ticket, &mut merged_inputs);
    }
    if let Some(ref repo) = fetched_repo {
        inject_repo_variables(repo, &mut merged_inputs);
    }
    let repo_owner: String = fetched_repo
        .as_ref()
        .and_then(|r| crate::github::parse_github_remote(&r.remote_url))
        .map(|(o, _)| o)
        .unwrap_or_default();
    if let Some(ref wt) = fetched_worktree {
        let repo_for_wt = match fetched_repo.as_ref() {
            Some(r) => std::borrow::Cow::Borrowed(r),
            None => std::borrow::Cow::Owned(
                crate::repo::RepoManager::new(conn, config).get_by_id(&wt.repo_id)?,
            ),
        };
        // Resolve the PR number once at workflow start (cwd-independent
        // `gh pr list --repo <slug> --head <branch>`), so downstream
        // scripts see `{{pr_number}}` deterministically — even on resume,
        // when the engine's worktree-path resolution may have fallen back
        // to the repo root and broken cwd-dependent `gh pr view`.
        let pr_number = crate::github::detect_pr_number(&repo_for_wt.remote_url, &wt.branch);
        inject_worktree_variables(
            wt,
            &repo_for_wt.default_branch,
            pr_number,
            &mut merged_inputs,
        );
    }

    // Persist inputs.
    if !merged_inputs.is_empty() {
        crate::workflow::set_workflow_run_inputs(conn, &wf_run.id, &merged_inputs)?;
    }

    Ok(RunSetup {
        wf_run_id: wf_run.id.clone(),
        parent_run_id: parent_run.id.clone(),
        inputs: merged_inputs,
        repo_id: effective_repo_id,
        snapshot_json,
        repo_owner,
        ticket_id: run_ticket_id,
    })
}

/// Build the engine of the run in `setup` and drive it to its end. `start` is what a queue
/// hands over with the run (#4020); a run started outside it takes its places as its row says.
fn run_engine(
    params: &WorkflowExecStandalone,
    start: Option<&runkon_queue::RunStart>,
    parent: Option<&ParentRun<'_>>,
    db: &std::path::Path,
    shared_conn: &Arc<std::sync::Mutex<Connection>>,
    pipeline: crate::pipeline::RunPipeline,
    setup: RunSetup,
) -> Result<WorkflowResult> {
    let RunSetup {
        wf_run_id,
        parent_run_id,
        inputs: merged_inputs,
        repo_id: effective_repo_id_owned,
        snapshot_json,
        repo_owner,
        ticket_id: run_ticket_id,
    } = setup;
    let config = &params.config;
    let workflow = &params.workflow;

    // -----------------------------------------------------------------------
    // Build the runkon-flow engine and execution state.
    // -----------------------------------------------------------------------

    // Reuse the snapshot JSON already computed during setup to avoid a second serialization.
    let mut rk_def = deserialize_workflow_snapshot(&snapshot_json)?;

    let mut rk_exec_config = params.exec_config.clone();
    if let Some(start) = start {
        start.apply(&mut rk_exec_config);
    }
    let pools = tree_pools(
        shared_conn,
        db,
        &wf_run_id,
        parent,
        &mut rk_def,
        &mut rk_exec_config,
        config,
        params.conductor_bin_dir.as_deref(),
        std::path::Path::new(&params.working_dir),
        std::path::Path::new(&params.repo_path),
    )?;
    // A run without a worktree, repo and ticket can't be resumed: its checkout is temporary. So
    // it waits for a place in its own process.
    let waits_in_process = parent.is_none()
        && pools.store.is_some()
        && params.worktree_id.is_none()
        && effective_repo_id_owned.is_none()
        && run_ticket_id.is_none();

    let follower = new_pin_follower(
        &pipeline,
        &params.working_dir,
        &params.repo_path,
        db,
        &wf_run_id,
    );
    let RkEngineComponents {
        persistence,
        action_registry,
        child_runner,
    } = build_rk_engine_components(
        config,
        shared_conn,
        db,
        params.target_label.clone(),
        params.triggered_by_hook,
        params.runtime.clone(),
        super::runkon_bridge::FreshChildren::None,
        params.smoke.as_ref(),
        follower.clone(),
        &pools,
        params.agent_bin.clone(),
        params.branch_build.clone(),
    );

    let item_registry = Arc::new(super::runkon_bridge::build_rk_item_provider_registry(
        Arc::clone(shared_conn),
        config,
        effective_repo_id_owned.clone(),
    ));

    let script_env_provider = super::runkon_bridge::build_rk_script_env_provider(
        params.conductor_bin_dir.clone(),
        params.extra_plugin_dirs.clone(),
        Arc::new(config.clone()),
        Some(repo_owner.clone()),
        params.branch_build.clone(),
    );

    let run_ctx = build_run_context(
        &pipeline,
        follower.clone(),
        RunContextIds {
            working_dir: params.working_dir.clone(),
            repo_path: params.repo_path.clone(),
            worktree_id: params.worktree_id.clone(),
            ticket_id: run_ticket_id,
            repo_id: effective_repo_id_owned,
            run_id: wf_run_id.clone(),
            workflow_name: workflow.name.clone(),
            parent_run_id: parent_run_id_opt(&parent_run_id),
            shutdown: params.exec_config.shutdown.clone(),
        },
    );

    let schema_resolver = make_schema_resolver(
        workflow.name.clone(),
        params.working_dir.clone(),
        params.repo_path.clone(),
        run_ctx.clone(),
        follower,
    );

    if params.smoke.is_some() {
        // A smoke run is an engine dry run: runkon skips every script step
        // ("dry-run: script not executed") and auto-approves gates, so nothing
        // with side effects runs (iterate-pr's rebase-worktree can force-push).
        // The engine's start-of-run validation (gate types, executors, item
        // providers) still runs first, and agent calls hit the smoke stub.
        rk_exec_config.dry_run = true;
        rk_exec_config.poll_interval = std::time::Duration::from_millis(10);
    }
    let event_sinks: Arc<[Arc<dyn runkon_flow::EventSink>]> =
        Arc::from(params.exec_config.event_sinks.clone());

    let mut rk_state = build_rk_execution_state(RkStateArgs {
        persistence: Arc::clone(&persistence),
        action_registry,
        script_env_provider,
        workflow_run_id: wf_run_id.clone(),
        workflow_name: workflow.name.clone(),
        run_ctx,
        extra_plugin_dirs: params.extra_plugin_dirs.clone(),
        model: params.model.clone(),
        exec_config: rk_exec_config,
        inputs: merged_inputs,
        parent_run_id: parent_run_id.clone(),
        depth: params.depth,
        target_label: params.target_label.clone(),
        default_bot_name: params.default_bot_name.clone(),
        triggered_by_hook: params.triggered_by_hook,
        schema_resolver,
        child_runner,
        registry: item_registry,
        event_sinks: Arc::clone(&event_sinks),
    });

    let engine = build_flow_engine(
        &persistence,
        &event_sinks,
        params.working_dir.clone(),
        params.default_bot_name.clone(),
        config.clone(),
        db,
        &workflow.name,
        repo_owner,
        params.smoke.as_ref(),
        pools.store,
    )?;

    let smoke_stop = params.smoke.as_ref().and_then(|s| s.stopped_at());
    let exec_started = chrono::Utc::now();
    let usage_watch = UsageLimitWatch {
        shared_conn,
        config,
        run_id: &wf_run_id,
        since: exec_started,
        conductor_bin_dir: params.conductor_bin_dir.clone(),
        db_path: db.to_path_buf(),
        enabled: params.depth == 0 && params.smoke.is_none() && !params.exec_config.dry_run,
    };
    let _keep_awake = crate::keep_awake::hold(config.general.keep_awake && usage_watch.enabled);
    super::step_env::export_step_env(&mut rk_def, &wf_run_id);
    let ran = match parent {
        Some(parent) => run_as_child(&engine, &rk_def, rk_state, parent.ctx),
        None if waits_in_process => {
            // Only a context makes the engine wait in the process. The run stays a root: the
            // rest of this one is empty, or the run's own.
            let ctx = runkon_flow::engine::ChildWorkflowContext::new(
                rk_state.run_ctx.clone(),
                Vec::new(),
                parent_run_id.clone(),
                None,
                Default::default(),
                Default::default(),
                Arc::from(Vec::new()),
            )
            .with_never_suspend(true);
            run_as_child(&engine, &rk_def, rk_state, &ctx)
        }
        None => engine.run(&rk_def, &mut rk_state),
    };
    let rk_result = match ran {
        Ok(r) => r,
        Err(e) => {
            usage_watch.on_engine_error(&e);
            if matches!(
                &e,
                runkon_flow::engine_error::EngineError::Cancelled(
                    runkon_flow::cancellation_reason::CancellationReason::LeaseLost
                )
            ) {
                // Belt-and-braces: kill any subprocess PIDs the dead engine left
                // behind. signal_lease_abort fires registry.cancel, but this
                // ensures termination even if the cancel path had no PID.
                terminate_subprocesses_on_lease_lost(shared_conn, &wf_run_id, "run");
            }
            if matches!(
                &e,
                runkon_flow::engine_error::EngineError::Cancelled(
                    runkon_flow::cancellation_reason::CancellationReason::UserRequested(_)
                )
            ) {
                if let Some(point) = &smoke_stop {
                    match lock_shared(shared_conn) {
                        Ok(guard) => cancel_smoke_driver(
                            &AgentManager::new(&guard),
                            &parent_run_id,
                            &point.reason(),
                        ),
                        Err(e) => tracing::warn!(
                            "Failed to lock connection for parent run {parent_run_id}: {e}"
                        ),
                    }
                }
            }
            return Err(map_engine_error(e, &workflow.name, "run"));
        }
    };

    // Waiting for a pool place isn't an ending: the queue's runner resumes the run, or the one
    // that serves outside runs ([`crate::queue::outside`]).
    if rk_result.suspended.is_some() {
        return Ok(rk_result);
    }

    // Close the parent agent run. It was created without a subprocess_pid (workflow
    // parent runs never spawn a subprocess), so the orphan reaper would sweep it the
    // moment the workflow_run becomes terminal unless we explicitly mark it done here.
    {
        let guard = lock_shared(shared_conn)?;
        finalize_driver(
            &AgentManager::new(&guard),
            &parent_run_id,
            &workflow.name,
            &rk_result,
            smoke_stop.as_ref(),
        );
    }

    usage_watch.on_result(rk_result.all_succeeded);

    Ok(rk_result)
}

/// Why a completed run can be neither resumed nor restarted.
pub const COMPLETED_RUN_IS_FINAL: &str =
    "Cannot resume a completed workflow run: a completed run is final and can't be restarted. \
     Start a new run of the same workflow instead.";

/// Why a cancelled run can't be resumed.
pub const CANCELLED_RUN_IS_FINAL: &str = "Cannot resume a cancelled workflow run.";

/// The refusal for a run whose status is final (completed or cancelled), which no resume or
/// restart reopens. `None` for every other status.
///
/// [`crate::queue::resume_run`] says it for such a run, which the API answers with 409.
pub fn final_run_refusal(status: &WorkflowRunStatus) -> Option<&'static str> {
    match status {
        WorkflowRunStatus::Completed => Some(COMPLETED_RUN_IS_FINAL),
        WorkflowRunStatus::Cancelled => Some(CANCELLED_RUN_IS_FINAL),
        _ => None,
    }
}

/// The refusal for resuming a dismissed run, naming how to undo the dismissal (#4078).
/// `None` for a run that isn't dismissed.
pub fn dismissed_run_refusal(run: &runkon_flow::types::WorkflowRun) -> Option<String> {
    run.dismissed.then(|| {
        format!(
            "run {id} is dismissed; undo the dismissal first: conductor workflow dismiss {id} --undo",
            id = run.id
        )
    })
}

/// The refusal for resuming a run that was refused on purpose (#4077), naming the reason: a
/// resume would only refuse again. `None` for a run without the `refused` field.
pub fn refused_run_refusal(run: &crate::workflow::ConductorWorkflowRun) -> Option<String> {
    run.refused.as_ref().map(|refusal| {
        format!(
            "this run was refused on purpose: {}; resuming it would refuse again",
            refusal.reason
        )
    })
}

/// The refusal of the run `run` or of the root of its tree, when one was refused on purpose
/// (#4077). runkon gives every ancestor of a refused child the child's stop reason, so the root
/// carries it too. The one gate of every resume entry point; `None` when neither was refused.
pub fn refused_in_tree(
    conn: &Connection,
    run: &crate::workflow::ConductorWorkflowRun,
) -> Result<Option<String>> {
    if let Some(refusal) = refused_run_refusal(run) {
        return Ok(Some(refusal));
    }
    if run.parent_workflow_run_id.is_none() {
        return Ok(None);
    }
    let root = crate::waits::root_run_id(conn, &run.id)?;
    Ok(super::get_workflow_run(conn, &root)?
        .as_ref()
        .and_then(refused_run_refusal))
}

/// Why a run that an engine runs, or is about to, can't be resumed.
pub(crate) const ALREADY_RUNNING: &str =
    "Cannot resume a workflow run that is already running. If its process died, start the \
     queue runner (`conductor queue run`): it resumes dead runs.";

/// Why a restart takes no step.
pub(crate) const RESTART_WITH_STEP: &str =
    "Cannot use --restart and --from-step together: --restart re-runs all steps, \
     --from-step resumes from a specific step.";

/// Whether the engine that ran the `running` run `run` is gone: its lease ran out. False for a run
/// without an owner or a lease, which no engine has taken yet, and under the grace lease of a
/// resume (`mark_run_resuming`).
pub(crate) fn engine_is_gone(
    run: &runkon_flow::types::WorkflowRun,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    run.status == WorkflowRunStatus::Running
        && (run.owner_token.is_some() || run.lease_until.is_some())
        && run.lease_expired(now) == Some(true)
}

/// Validate resume preconditions that can be checked from status alone: the engine's last guard,
/// for the resumes that [`crate::queue::resume_run`] didn't check.
pub fn validate_resume_preconditions(
    status: &WorkflowRunStatus,
    restart: bool,
    from_step: Option<&str>,
) -> Result<()> {
    // runkon 0.16+ never reopens a completed run, so `restart` doesn't change this (#3982).
    if let Some(refusal) = final_run_refusal(status) {
        return Err(ConductorError::Workflow(refusal.to_string()));
    }
    if matches!(status, WorkflowRunStatus::Running) {
        return Err(ConductorError::Workflow(ALREADY_RUNNING.to_string()));
    }
    if restart && from_step.is_some() {
        return Err(ConductorError::Workflow(RESTART_WITH_STEP.to_string()));
    }
    Ok(())
}

/// Resume a workflow in a self-contained manner: opens its own database
/// connection. Designed for use in background threads.
pub fn resume_workflow_standalone(params: &WorkflowResumeStandalone) -> Result<WorkflowResult> {
    resume_standalone(params, &Default::default())
}

/// [`resume_workflow_standalone`] with the place and pool the queue's runner resumes the run
/// with (#4020).
pub fn resume_run_in_pools(
    params: &WorkflowResumeStandalone,
    resume: &runkon_queue::RunResume,
) -> Result<WorkflowResult> {
    let mut pools = runkon_flow::types::WorkflowExecConfig::default();
    resume.apply(&mut pools);
    resume_standalone(params, &pools)
}

fn resume_standalone(
    params: &WorkflowResumeStandalone,
    pools: &runkon_flow::types::WorkflowExecConfig,
) -> Result<WorkflowResult> {
    let db = params
        .db_path
        .clone()
        .unwrap_or_else(crate::config::db_path);

    let input = WorkflowResumeInput {
        config: &params.config,
        workflow_run_id: &params.workflow_run_id,
        model: params.model.as_deref(),
        runtime: params.runtime.as_deref(),
        from_step: params.from_step.as_deref(),
        restart: params.restart,
        conductor_bin_dir: params.conductor_bin_dir.clone(),
        branch_build: params.branch_build.clone(),
        event_sinks: params.event_sinks.clone(),
        db_path: Some(db),
        shutdown: params.shutdown.clone(),
        usage_admission: params.usage_admission.clone(),
    };

    resume_workflow_with(&input, pools, None)
}

/// Resume a failed or stalled workflow run from the point of failure.
///
/// Loads the workflow definition from the run's `definition_snapshot`, rebuilds
/// the skip set from completed steps, resets failed steps to pending, and
/// re-enters the execution loop.
pub fn resume_workflow(input: &WorkflowResumeInput<'_>) -> Result<WorkflowResult> {
    resume_workflow_with(input, &Default::default(), None)
}

/// [`resume_workflow`] for a child run of `parent`, with the parent's pool settings.
pub(crate) fn resume_child_workflow(
    input: &WorkflowResumeInput<'_>,
    parent: &ParentRun<'_>,
) -> Result<WorkflowResult> {
    resume_workflow_with(input, &parent.ctx.exec_config, Some(parent))
}

/// [`resume_workflow`], taking the run's pool settings (`agent_pool`, `pool_priority`,
/// `start_place` and `gate_place`) from `pools`. Its other fields aren't read. A run started
/// outside the queue takes the first two from its row instead.
fn resume_workflow_with(
    input: &WorkflowResumeInput<'_>,
    pools: &runkon_flow::types::WorkflowExecConfig,
    parent: Option<&ParentRun<'_>>,
) -> Result<WorkflowResult> {
    let config = input.config;
    let db = input.db_path.clone().unwrap_or_else(crate::config::db_path);
    let raw_conn = crate::db::open_database(&db)?;
    let shared_conn = Arc::new(std::sync::Mutex::new(raw_conn));

    // Pre-execution phase: validate, reset, and prepare. Lock shared_conn for the
    // duration so all mutations complete before the FlowEngine takes over.
    // Phase 1 (short lock): load and validate the run, find its paths and read the pipeline
    // it recorded. Nothing is changed yet.
    let (wf_run, all_steps, worktree_path, repo_path, snapshot_string, repo_owner, recorded) = {
        let guard = lock_shared(&shared_conn)?;
        let conn: &Connection = &guard;
        let wt_mgr = WorktreeManager::new(conn, config);

        // Load and validate the workflow run
        let wf_run =
            crate::workflow::get_workflow_run(conn, input.workflow_run_id)?.ok_or_else(|| {
                ConductorError::Workflow(format!(
                    "Workflow run not found: {}",
                    input.workflow_run_id
                ))
            })?;

        // A dead engine leaves its run `running`; it is as resumable as one marked so.
        let status = if engine_is_gone(&wf_run, chrono::Utc::now()) {
            &WorkflowRunStatus::NeedsResume
        } else {
            &wf_run.status
        };
        validate_resume_preconditions(status, input.restart, input.from_step)?;

        // A dismissed top-level run isn't resumable until the dismissal is undone (#4078). A
        // parent's resume of a child that was dismissed on its own still goes ahead.
        if parent.is_none() {
            if let Some(refusal) = dismissed_run_refusal(&wf_run) {
                return Err(ConductorError::Workflow(refusal));
            }
            // A refused run would only refuse again (#4077).
            if let Some(refusal) = refused_in_tree(conn, &wf_run)? {
                return Err(ConductorError::Workflow(refusal));
            }
        }

        // Load steps for --from-step validation and skip-count logging.
        // Note: FlowEngine::resume() issues a second get_steps() query after all
        // DB resets complete, so it reads the accurate post-reset state.
        let all_steps = crate::workflow::get_workflow_steps(conn, &wf_run.id)?;

        // Validate --from-step early (fail-fast before heavier worktree/snapshot operations)
        if let Some(from_step) = input.from_step {
            if !input.restart && !all_steps.iter().any(|s| s.step_name == from_step) {
                return Err(ConductorError::Workflow(format!(
                    "Step '{}' not found in workflow run '{}'",
                    from_step, wf_run.id
                )));
            }
        }

        // Fail early for ephemeral PR runs (no worktree_id, repo_id, or ticket_id).
        if wf_run.worktree_id.is_none() && wf_run.repo_id.is_none() && wf_run.ticket_id.is_none() {
            return Err(ConductorError::Workflow(format!(
            "Workflow run '{}' was an ephemeral PR run with no registered worktree — cannot resume.",
            wf_run.id
        )));
        }

        // Deserialize definition from snapshot
        let snapshot_string = wf_run
            .definition_snapshot
            .as_deref()
            .ok_or_else(|| {
                ConductorError::Workflow(format!(
                    "Workflow run '{}' has no definition snapshot — cannot resume.",
                    wf_run.id
                ))
            })?
            .to_string();

        // Determine execution paths based on target type.
        // - Worktree run: look up worktree and derive repo from it.
        // - Repo/ticket run: look up repo directly (via repo_id or ticket.repo_id).
        let (worktree_path, _worktree_slug, repo_path, repo_owner) = if let Some(wt_id) =
            wf_run.worktree_id.as_deref()
        {
            let worktree = wt_mgr.get_by_id(wt_id)?;
            let repo = crate::repo::RepoManager::new(conn, config).get_by_id(&worktree.repo_id)?;
            let owner = crate::github::parse_github_remote(&repo.remote_url)
                .map(|(o, _)| o)
                .unwrap_or_default();
            if std::path::Path::new(&worktree.path).exists() {
                (
                    worktree.path.clone(),
                    worktree.slug.clone(),
                    repo.local_path.clone(),
                    owner,
                )
            } else {
                tracing::warn!(
                    "Worktree path '{}' does not exist; falling back to repo root '{}'",
                    worktree.path,
                    repo.local_path
                );
                (
                    repo.local_path.clone(),
                    String::new(),
                    repo.local_path.clone(),
                    owner,
                )
            }
        } else {
            // Resolve repo_id from the run or via the linked ticket.
            // (The ephemeral guard above ensures at least one FK is set.)
            let effective_repo_id = if let Some(rid) = wf_run.repo_id.as_deref() {
                rid.to_string()
            } else {
                let tid = wf_run.ticket_id.as_deref().expect("ticket_id is Some when worktree_id and repo_id are both None — enforced by the ephemeral run guard above");
                crate::tickets::TicketSyncer::new(conn)
                    .get_by_id(tid)
                    .map_err(|e| {
                        ConductorError::Workflow(format!(
                            "Cannot resolve repo for ticket '{}' during resume: {e}",
                            tid
                        ))
                    })?
                    .repo_id
            };
            let repo = crate::repo::RepoManager::new(conn, config).get_by_id(&effective_repo_id)?;
            let owner = crate::github::parse_github_remote(&repo.remote_url)
                .map(|(o, _)| o)
                .unwrap_or_default();
            let path = repo.local_path.clone();
            (path.clone(), String::new(), path, owner)
        };

        let recorded = crate::workflow::get_workflow_run_pipeline(conn, &wf_run.id)?;

        (
            wf_run,
            all_steps,
            worktree_path,
            repo_path,
            snapshot_string,
            repo_owner,
            recorded,
        )
    };

    // Rebuild the pipeline from what the run recorded at start, never from the current
    // `pipeline.toml`: a resume reads the same base as the first attempt, and refuses a
    // cached base whose checksum differs. Before any state is reset, so a refusal leaves the
    // run as it was. Done without the database lock, like a run's start: a deleted cache
    // downloads here.
    let pipeline = crate::pipeline::RunPipeline::from_recorded_row(
        recorded.as_ref(),
        std::path::Path::new(&worktree_path),
        std::path::Path::new(&repo_path),
        crate::pipeline::FetchPolicy::FetchIfMissing,
    )?;

    // Phase 2 (lock again): admission, then reset the run's steps and status.
    let fresh_children = {
        let guard = lock_shared(&shared_conn)?;
        let conn: &Connection = &guard;

        // Usage admission (#3491) for a person-initiated resume of a top-level run,
        // before any status change so a refusal leaves the run as it was. The size
        // is the whole run's (conservative: part of it may already be done).
        if !matches!(input.usage_admission, crate::workflow::UsageAdmission::Skip) {
            if let Some(t) =
                crate::usage::admission::resume_admission_target(conn, config, &wf_run)?
            {
                if let Some(d) = usage_admission_for(
                    conn,
                    config,
                    &input.usage_admission,
                    &t.def,
                    Some(&t.repo_id),
                    &t.repo_path,
                    &t.working_dir,
                )? {
                    crate::usage::admission::set_run_admission(conn, &wf_run.id, &d)?;
                }
            }
        }

        // After a reboot a dead engine's PID can belong to another program (#3855).
        crate::workflow::clear_recycled_pids(conn, &wf_run.id)?;

        // Warn if any running steps have live subprocesses — terminate_subprocesses
        // (called inside mark_interrupted_steps_failed below) will kill them, but the warning
        // helps diagnose concurrent executor races (see issue #2221).
        let live_count = crate::workflow::count_live_subprocess_steps(conn, &wf_run.id)?;
        if live_count > 0 {
            tracing::warn!(
                run_id = %wf_run.id,
                live_count,
                "resume_workflow: {live_count} running step(s) have live subprocesses — \
                 terminating before reset"
            );
        }

        // Remove orphaned pending steps (registered but never started) before building the
        // skip set. These rows carry no useful state and would otherwise pollute step history.
        crate::workflow::delete_orphaned_pending_steps(conn, &wf_run.id)?;

        // Child workflows that must start fresh rather than resume their earlier
        // run: every `workflow:<name>` step at or after `from_step`, or all of
        // them on restart. Computed from `all_steps`, before the updates below.
        let step_positions: Vec<(&str, i64)> = all_steps
            .iter()
            .map(|s| (s.step_name.as_str(), s.position))
            .collect();
        let fresh_children = fresh_children_for(input.restart, input.from_step, &step_positions);

        // Update step rows in the DB and count how many completed steps will be skipped (for logging).
        let skip_count: usize = if input.restart {
            // Restart: supersede every completed row so nothing is skipped
            crate::workflow::supersede_steps_from_position(
                conn,
                &wf_run.id,
                0,
                crate::workflow::SUPERSEDED_ON_RESTART_MSG,
            )?;
            crate::workflow::mark_interrupted_steps_failed(conn, &wf_run.id)?;
            0
        } else {
            let completed_count = all_steps
                .iter()
                .filter(|s| s.status == WorkflowStepStatus::Completed)
                .count();

            let skip_count = if let Some(from_step) = input.from_step {
                let pos = step_position(&step_positions, from_step).ok_or_else(|| {
                    ConductorError::Workflow(format!(
                        "resume step '{}' not found in run '{}'",
                        from_step, wf_run.id
                    ))
                })?;

                let reset_count = all_steps
                    .iter()
                    .filter(|s| s.position >= pos && s.status == WorkflowStepStatus::Completed)
                    .count();
                // Supersede those steps in DB (kept as history, re-run as new rows)
                crate::workflow::supersede_steps_from_position(
                    conn,
                    &wf_run.id,
                    pos,
                    &crate::workflow::superseded_from_step_msg(from_step),
                )?;
                completed_count - reset_count
            } else {
                completed_count
            };

            // Running rows of a dead attempt become failed; failed rows stay as history
            crate::workflow::mark_interrupted_steps_failed(conn, &wf_run.id)?;
            skip_count
        };

        // A plain resume goes on at the gate the dead engine waited at, so that its time limit
        // and an answer given meanwhile count. One that runs earlier steps again asks again
        // later, and until then the old gate must neither be shown nor answered (#3855).
        if input.restart || input.from_step.is_some() {
            crate::workflow::supersede_waiting_gates(conn, &wf_run.id)?;
            // The child runs that fresh ones replace end here, so that one left waiting, as on a
            // pause, doesn't show its wait on this run again while the fresh one runs (#4501).
            // Before `mark_run_resuming`, which keeps this run's own pause for the engine.
            crate::workflow::end_replaced_children(
                conn,
                &wf_run.id,
                &|name| fresh_children.contains(name),
                &crate::workflow::replaced_on_resume_msg(input.from_step),
            )?;
        }

        // Reset run status to Running, under a grace lease so the dead-parent
        // reaper can't fail it before the engine takes ownership (#3076). This conductor-owned
        // write stays even though runkon reopens ended runs itself (`reopen_ended_run`): it runs
        // only after `validate_resume_preconditions`, just before `FlowEngine::resume`, so the
        // run never reads `failed` once a resume is accepted. It refuses completed and cancelled
        // runs, which runkon 0.16+ treats as final (#3982).
        crate::workflow::mark_run_resuming(conn, &wf_run.id)?;

        tracing::info!(
            "Resuming workflow '{}' (run {}), {} completed steps to skip",
            wf_run.workflow_name,
            wf_run.id,
            skip_count,
        );

        fresh_children
    };
    // The grace lease of `mark_run_resuming`, held until the engine owns the run, however long
    // building it takes (#4441).
    let _start_lease = StartLease::hold(&db, &wf_run.id);

    // -----------------------------------------------------------------------
    // Build the FlowEngine and execution state.
    // -----------------------------------------------------------------------

    let mut rk_def = deserialize_workflow_snapshot(&snapshot_string)?;

    // Fill declared defaults missing from the stored inputs (runs started
    // before defaults were applied at run start). No required check, so an old
    // run never becomes unresumable.
    let mut resume_inputs = wf_run.inputs.clone();
    fill_workflow_input_defaults(&rk_def, &mut resume_inputs);
    if let Err(e) = check_declared_inputs_resolved(&rk_def, &resume_inputs) {
        // The run is already marked resuming; don't leave it stuck running.
        let msg = e.to_string();
        match lock_shared(&shared_conn) {
            Ok(guard) => {
                if let Err(update_err) = crate::workflow::update_workflow_status(
                    &guard,
                    &wf_run.id,
                    WorkflowRunStatus::Failed,
                    Some(&msg),
                    Some(&msg),
                ) {
                    tracing::warn!(
                        run_id = %wf_run.id,
                        "failed to mark run failed after an unresolved-input error: {update_err}"
                    );
                }
            }
            Err(lock_err) => tracing::warn!(
                run_id = %wf_run.id,
                "could not lock the database to mark run failed after an unresolved-input error: {lock_err}"
            ),
        }
        return Err(e);
    }
    if resume_inputs != wf_run.inputs {
        let guard = lock_shared(&shared_conn)?;
        crate::workflow::set_workflow_run_inputs(&guard, &wf_run.id, &resume_inputs)?;
    }

    let mut exec_config = runkon_flow::types::WorkflowExecConfig {
        shutdown: input.shutdown.clone(),
        agent_pool: pools.agent_pool.clone(),
        pool_priority: pools.pool_priority,
        start_place: pools.start_place.clone(),
        gate_place: pools.gate_place.clone(),
        ..runkon_flow::types::WorkflowExecConfig::default()
    };
    let tree = tree_pools(
        &shared_conn,
        &db,
        &wf_run.id,
        parent,
        &mut rk_def,
        &mut exec_config,
        config,
        input.conductor_bin_dir.as_deref(),
        std::path::Path::new(&worktree_path),
        std::path::Path::new(&repo_path),
    )?;
    let follower = new_pin_follower(&pipeline, &worktree_path, &repo_path, &db, &wf_run.id);
    let RkEngineComponents {
        persistence,
        action_registry,
        child_runner,
    } = build_rk_engine_components(
        config,
        &shared_conn,
        &db,
        wf_run.target_label.clone(),
        wf_run.is_triggered_by_hook(),
        input.runtime.map(String::from),
        fresh_children,
        None,
        follower.clone(),
        &tree,
        None,
        input.branch_build.clone(),
    );

    let item_registry = Arc::new(super::runkon_bridge::build_rk_item_provider_registry(
        Arc::clone(&shared_conn),
        config,
        wf_run.repo_id.clone(),
    ));

    let script_env_provider = super::runkon_bridge::build_rk_script_env_provider(
        input.conductor_bin_dir.clone(),
        vec![],
        Arc::new(config.clone()),
        Some(repo_owner.clone()),
        input.branch_build.clone(),
    );

    let run_ctx = build_run_context(
        &pipeline,
        follower.clone(),
        RunContextIds {
            working_dir: worktree_path.clone(),
            repo_path: repo_path.clone(),
            worktree_id: wf_run.worktree_id.clone(),
            ticket_id: wf_run.ticket_id.clone(),
            repo_id: wf_run.repo_id.clone(),
            run_id: wf_run.id.clone(),
            workflow_name: wf_run.workflow_name.clone(),
            parent_run_id: parent_run_id_opt(&wf_run.parent_run_id),
            shutdown: input.shutdown.clone(),
        },
    );

    let schema_resolver = make_schema_resolver(
        wf_run.workflow_name.clone(),
        worktree_path.clone(),
        repo_path.clone(),
        run_ctx.clone(),
        follower,
    );

    let event_sinks: Arc<[Arc<dyn runkon_flow::EventSink>]> = Arc::from(input.event_sinks.clone());

    let mut rk_state = build_rk_execution_state(RkStateArgs {
        persistence: Arc::clone(&persistence),
        action_registry,
        script_env_provider,
        workflow_run_id: wf_run.id.clone(),
        workflow_name: wf_run.workflow_name.clone(),
        run_ctx,
        extra_plugin_dirs: vec![],
        model: input.model.map(String::from),
        exec_config,
        inputs: resume_inputs,
        parent_run_id: wf_run.parent_run_id.clone(),
        depth: 0,
        target_label: wf_run.target_label.clone(),
        default_bot_name: wf_run.default_bot_name.clone(),
        triggered_by_hook: wf_run.is_triggered_by_hook(),
        schema_resolver,
        child_runner,
        registry: item_registry,
        event_sinks: Arc::clone(&event_sinks),
    });

    let engine = build_flow_engine(
        &persistence,
        &event_sinks,
        worktree_path,
        wf_run.default_bot_name.clone(),
        config.clone(),
        &db,
        &wf_run.workflow_name,
        repo_owner,
        None,
        tree.store,
    )?;

    let exec_started = chrono::Utc::now();
    let usage_watch = UsageLimitWatch {
        shared_conn: &shared_conn,
        config,
        run_id: &wf_run.id,
        since: exec_started,
        conductor_bin_dir: input.conductor_bin_dir.clone(),
        db_path: db.clone(),
        enabled: wf_run.parent_workflow_run_id.is_none() && !wf_run.dry_run,
    };
    let _keep_awake = crate::keep_awake::hold(config.general.keep_awake && usage_watch.enabled);
    super::step_env::export_step_env(&mut rk_def, &wf_run.id);
    let resumed = match parent {
        // With the places the parent's run tree holds, as in [`run_as_child`].
        Some(parent) => engine.resume_child(&rk_def, &mut rk_state, parent.ctx),
        None => engine.resume(&rk_def, &mut rk_state),
    };
    let rk_result = match resumed {
        Ok(r) => r,
        Err(e) => {
            usage_watch.on_engine_error(&e);
            if matches!(
                &e,
                runkon_flow::engine_error::EngineError::Cancelled(
                    runkon_flow::cancellation_reason::CancellationReason::LeaseLost
                )
            ) {
                // Belt-and-braces: kill any subprocess PIDs the dead engine left
                // behind. signal_lease_abort fires registry.cancel, but this
                // ensures termination even if the cancel path had no PID.
                terminate_subprocesses_on_lease_lost(&shared_conn, &wf_run.id, "resume");
            }
            return Err(map_engine_error(e, &wf_run.workflow_name, "resume"));
        }
    };

    // Waiting for a pool place isn't a failure: the queue's runner resumes the run again.
    if rk_result.suspended.is_none() {
        usage_watch.on_result(rk_result.all_succeeded);
    }

    Ok(rk_result)
}

/// Every gate type a run registers, with the extra fields it needs to parse.
/// Shared by the engine and `workflow validate` tests.
#[cfg(test)]
pub(crate) const RUN_GATE_TYPE_CASES: [(&str, &str); 4] = [
    ("human_approval", r#"prompt = "x""#),
    ("human_review", r#"prompt = "x""#),
    ("pr_approval", r#"mode = "review_decision""#),
    ("pr_checks", ""),
];

/// A one-gate workflow of the given type, for gate-type validation tests.
#[cfg(test)]
pub(crate) fn gate_test_def(gate_type: &str, extra: &str) -> runkon_flow::dsl::WorkflowDef {
    let src = format!(
        r#"workflow gate-test {{
            meta {{ trigger = "manual" targets = ["worktree"] }}
            gate {gate_type} {{ {extra} timeout = "1h" on_timeout = fail }}
        }}"#
    );
    runkon_flow::dsl::parse_workflow_str(&src, "<test>").unwrap()
}

#[cfg(test)]
mod tests {
    fn result_with_cause(
        reason: Option<runkon_flow::cancellation_reason::CancellationReason>,
    ) -> super::WorkflowResult {
        let mut extensions = runkon_flow::Extensions::default();
        if let Some(reason) = reason {
            extensions.insert(runkon_flow::RunCancellationCause { reason });
        }
        super::WorkflowResult {
            workflow_run_id: "r".into(),
            workflow_name: "w".into(),
            all_succeeded: false,
            total_duration_ms: 0,
            extensions,
            suspended: None,
        }
    }

    #[test]
    fn only_a_run_with_a_pool_or_a_place_opens_a_pool_store() {
        use runkon_flow::types::{WorkflowExecConfig, NO_AGENT_POOL};
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("pools.db");
        let queue = crate::config::QueueConfig::default();
        let opens =
            |config: &WorkflowExecConfig| super::run_pool_store(&db, config, &queue).unwrap();

        assert!(opens(&WorkflowExecConfig::default()).is_none());
        let pooled = WorkflowExecConfig {
            agent_pool: Some(runkon_pool::PoolKey::new("agent")),
            ..Default::default()
        };
        assert!(opens(&pooled).is_some());
        let placed = WorkflowExecConfig {
            start_place: Some(runkon_pool::Place {
                pool: runkon_pool::PoolKey::new("agent"),
                holder: runkon_pool::Holder::run("r", "start"),
                token: "t".into(),
                generation: 1,
                lease_until: crate::test_helpers::t0(),
                granted_at: crate::test_helpers::t0(),
                external: false,
            }),
            ..Default::default()
        };
        assert!(opens(&placed).is_some());
        // A merge run that keeps its place at gates: its script steps can still name a pool.
        let keeping = WorkflowExecConfig {
            agent_pool: Some(runkon_pool::PoolKey::new(NO_AGENT_POOL)),
            ..Default::default()
        };
        assert!(opens(&keeping).is_some());
        // A merge run with a place to give back at its gates.
        let merging = WorkflowExecConfig {
            agent_pool: Some(runkon_pool::PoolKey::new(NO_AGENT_POOL)),
            gate_place: Some(runkon_flow::types::GatePlace {
                pool: runkon_pool::PoolKey::new("merge:r/main"),
                holder: runkon_pool::Holder::queue_item("i", "merge"),
                priority: 0,
            }),
            ..Default::default()
        };
        assert!(opens(&merging).is_some());
    }

    #[test]
    fn cancellation_reason_text_reads_the_cause() {
        use runkon_flow::cancellation_reason::CancellationReason as R;
        let text = |r| super::cancellation_reason_text(&result_with_cause(r), "w");
        assert_eq!(
            text(Some(R::UserRequested(Some("stop".into())))).as_deref(),
            Some("stop")
        );
        assert_eq!(
            text(Some(R::UserRequested(None))).as_deref(),
            Some("Workflow 'w' cancelled")
        );
        assert!(text(Some(R::Timeout)).is_some());
        assert_eq!(text(Some(R::LeaseLost)), None);
        assert_eq!(text(None), None);
    }

    /// Run `finalize_driver` on a fresh running driver and return its
    /// (status, result_text).
    fn finalize(
        result: &super::WorkflowResult,
        smoke: Option<&crate::workflow::SmokeStopPoint>,
    ) -> (String, Option<String>) {
        let conn = crate::test_helpers::setup_db();
        let mgr = crate::agent::AgentManager::new(&conn);
        let run = mgr.create_run(Some("w1"), "workflow", None).unwrap();
        super::finalize_driver(&mgr, &run.id, "w", result, smoke);
        conn.query_row(
            "SELECT status, result_text FROM agent_runs WHERE id = ?1",
            [&run.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    }

    #[test]
    fn finalize_driver_completes_a_successful_run() {
        let mut result = result_with_cause(None);
        result.all_succeeded = true;
        let (status, text) = finalize(&result, None);
        assert_eq!(status, "completed");
        assert_eq!(text.as_deref(), Some("Workflow 'w' completed"));
    }

    #[test]
    fn finalize_driver_cancels_a_smoke_stop() {
        let point = crate::workflow::SmokeStopPoint {
            workflow: "w".into(),
            step: "a".into(),
            kind: crate::workflow::SmokeStopKind::Agent,
        };
        let (status, text) = finalize(&result_with_cause(None), Some(&point));
        assert_eq!(status, "cancelled");
        assert_eq!(text, Some(point.reason()));
    }

    #[test]
    fn finalize_driver_cancels_with_the_engine_cancellation_cause() {
        use runkon_flow::cancellation_reason::CancellationReason as R;
        let (status, text) = finalize(
            &result_with_cause(Some(R::UserRequested(Some("stop".into())))),
            None,
        );
        assert_eq!(status, "cancelled");
        assert_eq!(text.as_deref(), Some("stop"));
    }

    #[test]
    fn finalize_driver_fails_a_lease_lost_run_when_no_cancel_is_recorded() {
        use runkon_flow::cancellation_reason::CancellationReason as R;
        let (status, _) = finalize(&result_with_cause(Some(R::LeaseLost)), None);
        assert_eq!(status, "failed");
    }

    #[test]
    fn finalize_driver_cancels_a_stopped_run_with_its_reason() {
        let mut result = result_with_cause(None);
        result.extensions.insert(runkon_flow::RunStopCause {
            step_name: Some("check".into()),
            reason: "not merged: stale".into(),
        });
        let (status, text) = finalize(&result, None);
        assert_eq!(status, "cancelled");
        assert_eq!(
            text.as_deref(),
            Some("Workflow 'w' stopped: not merged: stale")
        );
    }

    #[test]
    fn finalize_driver_fails_a_run_without_a_cause() {
        let (status, text) = finalize(&result_with_cause(None), None);
        assert_eq!(status, "failed");
        assert_eq!(text.as_deref(), Some("Workflow 'w' failed"));
    }

    #[test]
    fn map_engine_error_distinguishes_lease_lost_from_cancel() {
        use runkon_flow::cancellation_reason::CancellationReason;
        use runkon_flow::engine_error::EngineError;
        assert!(matches!(
            super::map_engine_error(
                EngineError::Cancelled(CancellationReason::LeaseLost),
                "w",
                "run"
            ),
            ConductorError::WorkflowLeaseLost
        ));
        assert!(matches!(
            super::map_engine_error(
                EngineError::Cancelled(CancellationReason::UserRequested(None)),
                "w",
                "run"
            ),
            ConductorError::WorkflowCancelled
        ));
    }

    use super::*;
    use crate::test_helpers::TestDb;
    use runkon_flow::dsl::{InputDecl, InputType, WorkflowDef, WorkflowTrigger};
    use std::collections::HashMap;

    // -------------------------------------------------------------------------
    // require_output through conductor's schema resolver (#3277)
    // -------------------------------------------------------------------------

    /// Reports `OUTPUT_WARNING` like an agent whose result had no FLOW_OUTPUT block.
    struct NoOutputBlockExecutor(&'static str);

    impl runkon_flow::traits::action_executor::ActionExecutor for NoOutputBlockExecutor {
        fn name(&self) -> &str {
            self.0
        }

        fn execute(
            &self,
            _ctx: &dyn runkon_flow::traits::run_context::RunContext,
            _info: &runkon_flow::traits::action_executor::StepInfo,
            _params: &runkon_flow::traits::action_executor::ActionParams,
        ) -> runkon_flow::engine_error::Result<runkon_flow::traits::action_executor::ActionOutput>
        {
            Ok(runkon_flow::traits::action_executor::ActionOutput {
                metadata: HashMap::from([(
                    runkon_flow::constants::metadata_keys::OUTPUT_WARNING.to_string(),
                    "no FLOW_OUTPUT block".to_string(),
                )]),
                ..Default::default()
            })
        }
    }

    /// Run `body` as a one-step workflow whose executor reports no output block, with
    /// conductor's schema resolver reading `.conductor/schemas/s.yaml`. Returns whether
    /// the run succeeded and the step's persisted status and error.
    fn run_no_output_block_step(
        body: &str,
    ) -> (
        bool,
        runkon_flow::status::WorkflowStepStatus,
        Option<String>,
    ) {
        use runkon_flow::traits::persistence::prelude::*;
        use runkon_flow::traits::persistence::NewRun;

        let ws = tempfile::tempdir().unwrap();
        let schemas = ws.path().join(".conductor/schemas");
        std::fs::create_dir_all(&schemas).unwrap();
        std::fs::write(schemas.join("s.yaml"), "fields:\n  ok: boolean\n").unwrap();
        let ws_path = ws.path().to_string_lossy().to_string();

        let def = runkon_flow::dsl::parse_workflow_str(
            &format!("workflow w {{\n  meta {{ trigger = \"manual\" targets = [\"worktree\"] }}\n  {body}\n}}"),
            "<test>",
        )
        .unwrap();
        let engine = runkon_flow::FlowEngineBuilder::new()
            .action(Box::new(NoOutputBlockExecutor("a")))
            .build()
            .unwrap();
        let persistence =
            Arc::new(runkon_flow::persistence_memory::InMemoryWorkflowPersistence::new());
        let run = persistence
            .create_run(
                NewRun {
                    workflow_name: "w".to_string(),
                    parent_run_id: String::new(),
                    dry_run: false,
                    trigger: "test".to_string(),
                    definition_snapshot: None,
                    parent_workflow_run_id: None,
                },
                crate::test_helpers::t0(),
            )
            .unwrap();
        let mut state = runkon_flow::test_helpers::make_test_execution_state(
            Arc::clone(&persistence)
                as Arc<dyn runkon_flow::traits::persistence::WorkflowPersistence>,
            run.id,
        );
        state.workflow_name = "w".to_string();
        state.action_registry = Arc::new(
            runkon_flow::traits::action_executor::ActionRegistry::from_executors(
                HashMap::from([(
                    "a".to_string(),
                    Box::new(NoOutputBlockExecutor("a"))
                        as Box<dyn runkon_flow::traits::action_executor::ActionExecutor>,
                )]),
                None,
            ),
        );
        state.schema_resolver = Some(make_schema_resolver(
            "w".to_string(),
            ws_path.clone(),
            ws_path.clone(),
            Arc::new(crate::workflow::run_context::WorktreeRunContext::new(
                ws_path.clone(),
                ws_path,
                None,
                None,
                None,
                "r",
                "w",
                None,
                None,
            )),
            Arc::new(crate::pipeline::PinFollower::new(
                ws.path(),
                ws.path(),
                ws.path().join("unused.db"),
                "r",
                None,
            )),
        ));
        let result = engine.run(&def, &mut state).unwrap();
        let steps = persistence.get_steps(&result.workflow_run_id).unwrap();
        let step = steps.iter().find(|s| s.step_name == "a").unwrap();
        (
            result.all_succeeded,
            step.status.clone(),
            step.step_error.clone(),
        )
    }

    #[test]
    fn schema_step_without_output_block_fails_via_engine_require_output() {
        let (ok, status, err) = run_no_output_block_step("call a { output = s }");
        assert!(!ok, "a schema step with no output block must fail the run");
        assert_eq!(status, runkon_flow::status::WorkflowStepStatus::Failed);
        assert_eq!(err.as_deref(), Some("no FLOW_OUTPUT block"));
    }

    #[test]
    fn step_without_schema_keeps_warning_only_behaviour() {
        let (ok, status, _) = run_no_output_block_step("call a");
        assert!(ok);
        assert_eq!(status, runkon_flow::status::WorkflowStepStatus::Completed);
    }

    // -------------------------------------------------------------------------
    // fresh_children_for
    // -------------------------------------------------------------------------

    const STEPS: [(&str, i64); 4] = [
        ("lint", 0),
        ("workflow:child-a", 1),
        ("mid", 2),
        ("workflow:child-b", 3),
    ];

    #[test]
    fn fresh_children_restart_is_all() {
        let f = fresh_children_for(true, Some("lint"), &STEPS);
        assert!(f.contains("child-a") && f.contains("anything"));
    }

    #[test]
    fn fresh_children_no_from_step_is_none() {
        let f = fresh_children_for(false, None, &STEPS);
        assert!(!f.contains("child-a") && !f.contains("child-b"));
    }

    #[test]
    fn fresh_children_unknown_from_step_is_none() {
        let f = fresh_children_for(false, Some("nope"), &STEPS);
        assert!(!f.contains("child-a") && !f.contains("child-b"));
    }

    #[test]
    fn fresh_children_from_earlier_step_includes_later_children() {
        let f = fresh_children_for(false, Some("lint"), &STEPS);
        assert!(f.contains("child-a") && f.contains("child-b"));
    }

    #[test]
    fn fresh_children_from_middle_step_excludes_earlier_children() {
        let f = fresh_children_for(false, Some("mid"), &STEPS);
        assert!(!f.contains("child-a") && f.contains("child-b"));
    }

    #[test]
    fn fresh_children_from_workflow_step_includes_itself() {
        let f = fresh_children_for(false, Some("workflow:child-a"), &STEPS);
        assert!(f.contains("child-a") && f.contains("child-b"));
    }

    #[test]
    fn step_position_finds_by_name() {
        assert_eq!(step_position(&STEPS, "mid"), Some(2));
        assert_eq!(step_position(&STEPS, "nope"), None);
    }

    // -------------------------------------------------------------------------
    // apply_workflow_input_defaults
    // -------------------------------------------------------------------------

    fn make_wf(inputs: Vec<InputDecl>) -> WorkflowDef {
        WorkflowDef {
            name: "test-wf".to_string(),
            title: None,
            description: String::new(),
            trigger: WorkflowTrigger::Manual,
            targets: vec![],
            group: None,
            inputs,
            body: vec![],
            always: vec![],
            source_path: String::new(),
            schedule: None,
        }
    }

    fn input_decl(
        name: &str,
        required: bool,
        input_type: InputType,
        default: Option<&str>,
    ) -> InputDecl {
        InputDecl {
            name: name.to_string(),
            required,
            input_type,
            default: default.map(str::to_string),
            description: None,
        }
    }

    #[test]
    fn declared_inputs_check_catches_unapplied_defaults() {
        let wf = make_wf(vec![
            input_decl("auto_rereview", false, InputType::String, Some("true")),
            input_decl("confirm", false, InputType::Boolean, None),
            input_decl("opt", false, InputType::String, None),
        ]);
        let err = check_declared_inputs_resolved(&wf, &HashMap::new()).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("test-wf"), "{msg}");
        assert!(msg.contains("'auto_rereview'"), "{msg}");
        assert!(msg.contains("'confirm'"), "{msg}");
        assert!(!msg.contains("'opt'"), "{msg}");
    }

    #[test]
    fn declared_inputs_check_passes_after_fill() {
        let wf = make_wf(vec![
            input_decl("auto_rereview", false, InputType::String, Some("true")),
            input_decl("confirm", false, InputType::Boolean, None),
        ]);
        let mut inputs = HashMap::new();
        apply_workflow_input_defaults(&wf, &mut inputs).unwrap();
        check_declared_inputs_resolved(&wf, &inputs).expect("filled inputs resolve");
    }

    #[test]
    fn declared_inputs_check_accepts_empty_string_and_absent_optional() {
        let wf = make_wf(vec![
            input_decl("since", false, InputType::String, Some("")),
            input_decl("opt", false, InputType::String, None),
        ]);
        let inputs = HashMap::from([("since".to_string(), String::new())]);
        check_declared_inputs_resolved(&wf, &inputs).expect("empty string is a value");
    }

    #[test]
    fn check_required_inputs_errors_naming_the_missing_input() {
        let wf = make_wf(vec![input_decl("ticket", true, InputType::String, None)]);
        let err = check_required_workflow_inputs(&wf, &HashMap::new()).unwrap_err();
        assert!(err.to_string().contains("'ticket'"), "{err}");
    }

    #[test]
    fn missing_required_inputs_lists_every_missing_name_in_order() {
        let wf = make_wf(vec![
            input_decl("a", true, InputType::String, None),
            input_decl("opt", false, InputType::String, None),
            input_decl("b", true, InputType::String, None),
            input_decl("c", true, InputType::String, None),
        ]);
        let inputs = HashMap::from([("b".to_string(), "1".to_string())]);
        assert_eq!(missing_required_workflow_inputs(&wf, &inputs), ["a", "c"]);
    }

    #[test]
    fn check_required_inputs_accepts_present_or_optional() {
        let wf = make_wf(vec![
            input_decl("ticket", true, InputType::String, None),
            input_decl("opt", false, InputType::String, None),
        ]);
        let inputs = HashMap::from([("ticket".to_string(), "1".to_string())]);
        check_required_workflow_inputs(&wf, &inputs).expect("required present, optional absent");
    }

    #[test]
    fn apply_defaults_missing_required_returns_error() {
        let wf = make_wf(vec![input_decl("ticket", true, InputType::String, None)]);
        let mut inputs = HashMap::new();
        let err = apply_workflow_input_defaults(&wf, &mut inputs).unwrap_err();
        assert!(
            err.to_string().contains("Missing required input: 'ticket'"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn apply_defaults_present_required_ok() {
        let wf = make_wf(vec![input_decl("ticket", true, InputType::String, None)]);
        let mut inputs = HashMap::from([("ticket".to_string(), "PROJ-1".to_string())]);
        apply_workflow_input_defaults(&wf, &mut inputs).expect("should succeed");
    }

    #[test]
    fn apply_defaults_inserts_default_when_key_absent() {
        let wf = make_wf(vec![input_decl(
            "env",
            false,
            InputType::String,
            Some("staging"),
        )]);
        let mut inputs = HashMap::new();
        apply_workflow_input_defaults(&wf, &mut inputs).expect("should succeed");
        assert_eq!(inputs.get("env").map(String::as_str), Some("staging"));
    }

    #[test]
    fn apply_defaults_does_not_override_existing_value() {
        let wf = make_wf(vec![input_decl(
            "env",
            false,
            InputType::String,
            Some("staging"),
        )]);
        let mut inputs = HashMap::from([("env".to_string(), "production".to_string())]);
        apply_workflow_input_defaults(&wf, &mut inputs).expect("should succeed");
        assert_eq!(inputs.get("env").map(String::as_str), Some("production"));
    }

    #[test]
    fn apply_defaults_boolean_input_defaults_to_false() {
        let wf = make_wf(vec![input_decl("dry_run", false, InputType::Boolean, None)]);
        let mut inputs = HashMap::new();
        apply_workflow_input_defaults(&wf, &mut inputs).expect("should succeed");
        assert_eq!(inputs.get("dry_run").map(String::as_str), Some("false"));
    }

    #[test]
    fn apply_defaults_required_with_default_absent_returns_error() {
        // required=true takes priority over default — absent required inputs are always an error.
        let wf = make_wf(vec![input_decl(
            "ticket",
            true,
            InputType::String,
            Some("fallback"),
        )]);
        let mut inputs = HashMap::new();
        let err = apply_workflow_input_defaults(&wf, &mut inputs).unwrap_err();
        assert!(
            err.to_string().contains("Missing required input: 'ticket'"),
            "unexpected error: {err}"
        );
    }

    // -------------------------------------------------------------------------
    // validate_resume_preconditions
    // -------------------------------------------------------------------------

    #[test]
    fn validate_resume_completed_without_restart_errors() {
        let err =
            validate_resume_preconditions(&WorkflowRunStatus::Completed, false, None).unwrap_err();
        assert!(
            err.to_string().contains("Cannot resume a completed"),
            "unexpected error: {err}"
        );
    }

    /// runkon 0.16+ refuses to reopen a completed run, so `--restart` is refused too, and the
    /// message points to a new run instead of suggesting `--restart` (#3982).
    #[test]
    fn validate_resume_completed_with_restart_errors() {
        for restart in [false, true] {
            let err = validate_resume_preconditions(&WorkflowRunStatus::Completed, restart, None)
                .unwrap_err()
                .to_string();
            assert!(err.contains("Cannot resume a completed"), "{err}");
            assert!(err.contains("Start a new run"), "{err}");
            assert!(!err.contains("--restart"), "{err}");
        }
    }

    #[test]
    fn validate_resume_running_errors() {
        let err =
            validate_resume_preconditions(&WorkflowRunStatus::Running, false, None).unwrap_err();
        assert!(
            err.to_string().contains("already running"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_resume_cancelled_errors() {
        let err =
            validate_resume_preconditions(&WorkflowRunStatus::Cancelled, false, None).unwrap_err();
        assert!(
            err.to_string().contains("Cannot resume a cancelled"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_resume_restart_with_from_step_errors() {
        let err = validate_resume_preconditions(&WorkflowRunStatus::Failed, true, Some("step-2"))
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("Cannot use --restart and --from-step"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_resume_failed_without_restart_ok() {
        validate_resume_preconditions(&WorkflowRunStatus::Failed, false, None)
            .expect("resuming a failed run should be allowed");
    }

    #[test]
    fn validate_resume_failed_with_restart_ok() {
        validate_resume_preconditions(&WorkflowRunStatus::Failed, true, None)
            .expect("restarting a failed run should be allowed");
    }

    #[test]
    fn validate_resume_needs_resume_ok() {
        // NeedsResume falls through to Ok(()) — it is an explicitly resumable status.
        validate_resume_preconditions(&WorkflowRunStatus::NeedsResume, false, None)
            .expect("NeedsResume should be resumable");
    }

    #[test]
    fn validate_resume_cancelling_ok() {
        // Cancelling falls through to Ok(()) — partial cancellation can be resumed.
        validate_resume_preconditions(&WorkflowRunStatus::Cancelling, false, None)
            .expect("Cancelling should be resumable");
    }

    #[test]
    fn validate_resume_stopped_ok() {
        // A stopped run resumes like a failed one: the stopping step runs again (#3747).
        validate_resume_preconditions(&WorkflowRunStatus::Stopped, false, None)
            .expect("Stopped should be resumable");
    }

    #[test]
    fn validate_resume_waiting_ok() {
        // Waiting falls through to Ok(()) — it is an explicitly resumable status.
        validate_resume_preconditions(&WorkflowRunStatus::Waiting, false, None)
            .expect("Waiting should be resumable");
    }

    #[test]
    fn final_run_refusal_only_for_completed_and_cancelled() {
        assert_eq!(
            final_run_refusal(&WorkflowRunStatus::Completed),
            Some(COMPLETED_RUN_IS_FINAL)
        );
        assert_eq!(
            final_run_refusal(&WorkflowRunStatus::Cancelled),
            Some(CANCELLED_RUN_IS_FINAL)
        );
        for status in [
            WorkflowRunStatus::Failed,
            WorkflowRunStatus::Stopped,
            WorkflowRunStatus::Running,
            WorkflowRunStatus::Waiting,
            WorkflowRunStatus::NeedsResume,
        ] {
            assert_eq!(final_run_refusal(&status), None, "{status:?}");
        }
    }

    // -------------------------------------------------------------------------
    // guard_active_run
    // -------------------------------------------------------------------------

    fn setup_guard_db() -> rusqlite::Connection {
        crate::test_helpers::setup_db()
    }

    fn make_running_workflow_run(
        conn: &rusqlite::Connection,
        wt_id: &str,
        wf_name: &str,
    ) -> String {
        let agent_mgr = crate::agent::AgentManager::new(conn);
        let parent = agent_mgr.create_run(Some(wt_id), "workflow", None).unwrap();
        let run = crate::workflow::create_workflow_run(
            conn,
            wf_name,
            Some(wt_id),
            &parent.id,
            false,
            "manual",
            None,
        )
        .unwrap();
        // Transition to Running so it counts as an active run.
        conn.execute(
            "UPDATE workflow_runs SET status = 'running' WHERE id = ?1",
            rusqlite::params![run.id],
        )
        .unwrap();
        run.id.clone()
    }

    #[test]
    fn guard_active_run_returns_already_active_when_run_exists() {
        let conn = setup_guard_db();
        let wf_name = "my-workflow";
        make_running_workflow_run(&conn, "w1", wf_name);
        let err = guard_active_run(&conn, "w1", false).unwrap_err();
        assert!(
            matches!(err, crate::error::ConductorError::WorkflowRunAlreadyActive { ref name } if name == wf_name),
            "expected WorkflowRunAlreadyActive, got: {err}"
        );
    }

    #[test]
    fn guard_active_run_ok_when_no_active_run() {
        let conn = setup_guard_db();
        // No workflow runs exist — guard should pass.
        guard_active_run(&conn, "w1", false).expect("no active run should return Ok");
    }

    #[test]
    fn guard_active_run_force_cancels_active_run() {
        let conn = setup_guard_db();
        let run_id = make_running_workflow_run(&conn, "w1", "my-wf");
        guard_active_run(&conn, "w1", true).expect("force should cancel and return Ok");

        // The previously active run must now be cancelled.
        let row: String = conn
            .query_row(
                "SELECT status FROM workflow_runs WHERE id = ?1",
                rusqlite::params![run_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            row, "cancelled",
            "active run should be cancelled after force override"
        );
    }

    #[test]
    fn guard_active_run_ok_when_only_completed_runs_exist() {
        let conn = setup_guard_db();
        let agent_mgr = crate::agent::AgentManager::new(&conn);
        let parent = agent_mgr.create_run(Some("w1"), "workflow", None).unwrap();
        let run = crate::workflow::create_workflow_run(
            &conn,
            "wf",
            Some("w1"),
            &parent.id,
            false,
            "manual",
            None,
        )
        .unwrap();
        conn.execute(
            "UPDATE workflow_runs SET status = 'completed' WHERE id = ?1",
            rusqlite::params![run.id],
        )
        .unwrap();

        // Completed run is not "active" — guard should pass.
        guard_active_run(&conn, "w1", false).expect("completed run should not block new run");
    }

    // -------------------------------------------------------------------------
    // inject_ticket_variables / inject_worktree_variables / inject_repo_variables
    // -------------------------------------------------------------------------

    fn make_ticket() -> crate::tickets::Ticket {
        crate::tickets::Ticket {
            id: "t1".into(),
            source_id: "42".into(),
            source_type: "github".into(),
            title: "Fix bug".into(),
            body: "body text".into(),
            state: "open".into(),
            url: "https://github.com/org/repo/issues/42".into(),
            priority: None,
            repo_id: "r1".into(),
            labels: String::new(),
            raw_json: "{}".into(),
            synced_at: "2024-01-01T00:00:00Z".into(),
            assignee: None,
            workflow: None,
            agent_map: None,
        }
    }

    #[test]
    fn inject_ticket_variables_populates_all_keys() {
        let ticket = make_ticket();
        let mut inputs = HashMap::new();
        inject_ticket_variables(&ticket, &mut inputs);

        assert_eq!(inputs["ticket_id"], "t1");
        assert_eq!(inputs["ticket_source_id"], "42");
        assert_eq!(inputs["ticket_source_type"], "github");
        assert_eq!(inputs["ticket_title"], "Fix bug");
        assert_eq!(inputs["ticket_body"], "body text");
        assert_eq!(
            inputs["ticket_url"],
            "https://github.com/org/repo/issues/42"
        );
        assert_eq!(inputs["ticket_raw_json"], "{}");
    }

    #[test]
    fn inject_ticket_variables_does_not_overwrite_existing_keys() {
        let ticket = make_ticket();
        let mut inputs = HashMap::new();
        inputs.insert("ticket_title".into(), "caller-supplied".into());
        inject_ticket_variables(&ticket, &mut inputs);
        assert_eq!(
            inputs["ticket_title"], "caller-supplied",
            "pre-existing key must not be overwritten"
        );
    }

    #[test]
    fn inject_worktree_variables_populates_branch_and_base() {
        let conn = crate::test_helpers::setup_db();
        let config = crate::config::Config::default();
        let wt_mgr = crate::worktree::WorktreeManager::new(&conn, &config);
        let wt = wt_mgr.get_by_id("w1").unwrap();
        let mut inputs = HashMap::new();
        inject_worktree_variables(&wt, "main", None, &mut inputs);
        assert!(
            inputs.contains_key("worktree_branch"),
            "worktree_branch must be injected"
        );
        assert!(
            inputs.contains_key("feature_base_branch"),
            "feature_base_branch must be injected"
        );
        assert!(
            !inputs.contains_key("pr_number"),
            "pr_number must not be injected when None is passed"
        );
    }

    #[test]
    fn inject_worktree_variables_persists_pr_number_when_some() {
        let conn = crate::test_helpers::setup_db();
        let config = crate::config::Config::default();
        let wt_mgr = crate::worktree::WorktreeManager::new(&conn, &config);
        let wt = wt_mgr.get_by_id("w1").unwrap();
        let mut inputs = HashMap::new();
        inject_worktree_variables(&wt, "main", Some(2946), &mut inputs);
        assert_eq!(
            inputs.get("pr_number").map(String::as_str),
            Some("2946"),
            "pr_number must be injected as a string when Some"
        );
    }

    #[test]
    fn conductor_injected_variables_cover_inject_fns() {
        let conn = crate::test_helpers::setup_db();
        let config = crate::config::Config::default();
        let wt = crate::worktree::WorktreeManager::new(&conn, &config)
            .get_by_id("w1")
            .unwrap();
        let repo = crate::repo::Repo {
            id: "r1".into(),
            slug: "repo".into(),
            local_path: "/repo".into(),
            remote_url: String::new(),
            default_branch: "main".into(),
            workspace_dir: String::new(),
            created_at: "2024-01-01T00:00:00Z".into(),
            model: None,
            allow_agent_issue_creation: false,
            runtime_overrides: None,
        };
        let mut inputs = HashMap::new();
        inject_worktree_variables(&wt, "main", Some(1), &mut inputs);
        inject_ticket_variables(&make_ticket(), &mut inputs);
        inject_repo_variables(&repo, &mut inputs);
        let ctx = crate::workflow::run_context::WorktreeRunContext::new(
            "/work",
            "/repo",
            Some("w1".into()),
            Some("t1".into()),
            Some("r1".into()),
            "run-1",
            "wf",
            None,
            None,
        );
        use runkon_flow::traits::run_context::RunContext;
        let mut keys: Vec<String> = inputs.keys().cloned().collect();
        keys.extend(ctx.injected_variables().keys().map(|k| k.to_string()));
        for key in keys {
            assert!(
                CONDUCTOR_INJECTED_VARIABLES.contains(&key.as_str()),
                "'{key}' is injected into runs but missing from CONDUCTOR_INJECTED_VARIABLES"
            );
        }
    }

    #[test]
    fn validation_engine_registers_run_gate_types() {
        let engine = build_validation_engine().expect("validation engine builds");
        for (gate_type, extra) in RUN_GATE_TYPE_CASES {
            let def = gate_test_def(gate_type, extra);
            if let Err(errs) = engine.validate(&def) {
                panic!("gate type {gate_type} rejected: {errs:?}");
            }
        }
    }

    // -------------------------------------------------------------------------
    // execute_workflow_standalone — error paths and run_id_notify
    // -------------------------------------------------------------------------

    fn make_standalone_params(
        db_path: std::path::PathBuf,
        ticket_id: Option<String>,
        run_id_notify: Option<crate::workflow::types::RunIdSlot>,
    ) -> WorkflowExecStandalone {
        WorkflowExecStandalone {
            usage_admission: Default::default(),
            worktree_id: if ticket_id.is_some() {
                Some("w1".into())
            } else {
                None
            },
            ticket_id,
            run_id_notify,
            db_path: Some(db_path),
            ..WorkflowExecStandalone::new(
                crate::config::Config::default(),
                make_wf(vec![]),
                "/tmp".into(),
                "/tmp".into(),
                crate::workflow::WorkflowExecConfig {
                    dry_run: false,
                    ..Default::default()
                },
            )
        }
    }

    #[test]
    fn execute_standalone_unknown_ticket_id_returns_error() {
        // workflow_runs.ticket_id has a FK constraint — providing a nonexistent ticket
        // causes the run-creation INSERT to fail, which is surfaced as an error from
        // execute_workflow_standalone before any agent work begins.
        let db_file = TestDb::new();
        {
            let conn = crate::test_helpers::open_test_db_file(db_file.path());
            crate::test_helpers::insert_test_repo(&conn, "r1", "test-repo", "/tmp/repo");
            crate::test_helpers::insert_test_worktree(&conn, "w1", "r1", "feat-test", "/tmp");
        }

        let params = make_standalone_params(
            db_file.path().to_path_buf(),
            Some("no-such-ticket".into()),
            None,
        );
        let result = execute_workflow_standalone(&params);
        assert!(
            result.is_err(),
            "nonexistent ticket_id must produce an error"
        );
    }

    // -------------------------------------------------------------------------
    // execute_workflow_standalone — the run's ticket (#3711)
    // -------------------------------------------------------------------------

    const T3711_ULID: &str = "01TESTTICKET0000000000000A";
    const FOREIGN_ULID: &str = "01TESTTICKET0000000000000B";

    /// Ticket variables a run gets: the keys compared between linked and unlinked runs.
    const TICKET_KEYS: &[&str] = &[
        "ticket_id",
        "ticket_source_id",
        "ticket_source_type",
        "ticket_title",
        "ticket_body",
        "ticket_url",
        "ticket_raw_json",
    ];

    /// A database with repo `r1` (a non-GitHub remote, so no `gh` call), worktree
    /// `w1` (linked to the ticket when `linked`) and GitHub ticket #42. A second repo,
    /// `other-repo`, has its own #42 ([`FOREIGN_ULID`]).
    fn seed_ticket_db(linked: bool) -> TestDb {
        let db_file = TestDb::new();
        let conn = crate::test_helpers::open_test_db_file(db_file.path());
        crate::test_helpers::insert_test_repo(&conn, "r1", "test-repo", "/tmp");
        conn.execute(
            "UPDATE repos SET remote_url = '/tmp/not-github.git' WHERE id = 'r1'",
            [],
        )
        .unwrap();
        crate::test_helpers::insert_test_worktree(&conn, "w1", "r1", "feat-test", "/tmp");
        conn.execute(
            "INSERT INTO tickets (id, repo_id, source_type, source_id, title, body, state, labels, url, synced_at, raw_json) \
             VALUES (?1, 'r1', 'github', '42', 'Fix the thing', 'The body', 'open', '[]', \
             'https://github.com/test/repo/issues/42', '2024-01-01T00:00:00Z', '{\"number\":42}')",
            [T3711_ULID],
        )
        .unwrap();
        crate::test_helpers::insert_test_repo(&conn, "r2", "other-repo", "/tmp/other-repo");
        conn.execute(
            "INSERT INTO tickets (id, repo_id, source_type, source_id, title, body, state, labels, url, synced_at, raw_json) \
             VALUES (?1, 'r2', 'github', '42', 'Their thing', '', 'open', '[]', '', \
             '2024-01-01T00:00:00Z', '{}')",
            [FOREIGN_ULID],
        )
        .unwrap();
        if linked {
            link_w1(db_file.path(), T3711_ULID);
        }
        db_file
    }

    /// Link worktree `w1` to the ticket `ticket_id`.
    fn link_w1(db: &std::path::Path, ticket_id: &str) {
        crate::db::open_database(db)
            .unwrap()
            .execute(
                "UPDATE worktrees SET ticket_id = ?1 WHERE id = 'w1'",
                [ticket_id],
            )
            .unwrap();
    }

    /// An empty workflow that declares the `ticket_id` input.
    fn ticket_id_wf() -> WorkflowDef {
        make_wf(vec![input_decl(
            "ticket_id",
            false,
            InputType::String,
            None,
        )])
    }

    /// Run an empty workflow on `w1` with no caller ticket and the given `ticket_id` input.
    fn run_on_w1(db: &std::path::Path, ticket_input: Option<&str>, dry_run: bool) -> Result<()> {
        let mut params = make_standalone_params(db.to_path_buf(), None, None);
        params.worktree_id = Some("w1".into());
        params.exec_config.dry_run = dry_run;
        if let Some(v) = ticket_input {
            params.inputs.insert("ticket_id".into(), v.into());
        }
        execute_workflow_standalone(&params).map(|_| ())
    }

    fn ticket_vars(inputs: &HashMap<String, String>) -> Vec<(String, Option<String>)> {
        TICKET_KEYS
            .iter()
            .map(|k| (k.to_string(), inputs.get(*k).cloned()))
            .collect()
    }

    fn run_ticket_column(db: &std::path::Path) -> Option<String> {
        let conn = crate::db::open_database(db).unwrap();
        conn.query_row("SELECT ticket_id FROM workflow_runs LIMIT 1", [], |r| {
            r.get(0)
        })
        .unwrap()
    }

    fn worktree_link(db: &std::path::Path) -> Option<String> {
        let conn = crate::db::open_database(db).unwrap();
        conn.query_row("SELECT ticket_id FROM worktrees WHERE id = 'w1'", [], |r| {
            r.get(0)
        })
        .unwrap()
    }

    #[test]
    fn execute_standalone_unlinked_worktree_resolves_ticket_id_input() {
        let unlinked = seed_ticket_db(false);
        run_on_w1(unlinked.path(), Some("42"), false).expect("run on unlinked worktree");
        let inputs = stored_inputs(unlinked.path()).expect("run row");
        assert_eq!(inputs["ticket_id"], T3711_ULID);
        assert_eq!(inputs["ticket_source_id"], "42");
        assert_eq!(inputs["ticket_source_type"], "github");
        assert_eq!(inputs["ticket_title"], "Fix the thing");
        assert_eq!(inputs["ticket_body"], "The body");
        assert_eq!(
            inputs["ticket_url"],
            "https://github.com/test/repo/issues/42"
        );
        assert_eq!(inputs["ticket_raw_json"], "{\"number\":42}");
        assert_eq!(
            run_ticket_column(unlinked.path()).as_deref(),
            Some(T3711_ULID)
        );
        assert_eq!(
            worktree_link(unlinked.path()).as_deref(),
            Some(T3711_ULID),
            "a top-level run links the worktree to the ticket it resolved"
        );

        // The same run on a linked worktree with no input gets the same variables.
        let linked = seed_ticket_db(true);
        run_on_w1(linked.path(), None, false).expect("run on linked worktree");
        let linked_inputs = stored_inputs(linked.path()).expect("run row");
        assert_eq!(ticket_vars(&inputs), ticket_vars(&linked_inputs));
        assert_eq!(
            run_ticket_column(linked.path()).as_deref(),
            Some(T3711_ULID)
        );
    }

    #[test]
    fn execute_standalone_ticket_id_input_accepts_hash_and_ulid() {
        for (linked, spec) in [false, true]
            .into_iter()
            .flat_map(|l| ["#42", "test-repo#42", T3711_ULID].map(|s| (l, s)))
        {
            let db = seed_ticket_db(linked);
            run_on_w1(db.path(), Some(spec), false).expect("run");
            let inputs = stored_inputs(db.path()).expect("run row");
            assert_eq!(inputs["ticket_id"], T3711_ULID, "spec {spec}");
            assert_eq!(inputs["ticket_source_id"], "42", "spec {spec}");
            assert_eq!(
                run_ticket_column(db.path()).as_deref(),
                Some(T3711_ULID),
                "spec {spec}"
            );
        }
    }

    #[test]
    fn execute_standalone_unknown_ticket_id_input_fails_before_any_row() {
        let db = seed_ticket_db(false);
        let err = run_on_w1(db.path(), Some("999"), false).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("ticket_id '999'"), "got: {msg}");
        assert!(
            msg.contains("conductor tickets sync test-repo"),
            "got: {msg}"
        );
        let conn = crate::db::open_database(db.path()).unwrap();
        let count = |table: &str| -> i64 {
            conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(count("workflow_runs"), 0);
        assert_eq!(count("agent_runs"), 0);
        assert_eq!(worktree_link(db.path()), None);
    }

    #[test]
    fn execute_standalone_linked_worktree_injects_ticket_without_caller_id() {
        let db = seed_ticket_db(true);
        run_on_w1(db.path(), None, false).expect("run");
        let inputs = stored_inputs(db.path()).expect("run row");
        assert_eq!(inputs["ticket_id"], T3711_ULID);
        assert_eq!(inputs["ticket_source_id"], "42");
        assert_eq!(inputs["ticket_title"], "Fix the thing");
    }

    /// A workflow that declares `ticket_id required` (#3971).
    fn required_ticket_id_wf() -> WorkflowDef {
        make_wf(vec![input_decl("ticket_id", true, InputType::String, None)])
    }

    #[test]
    fn fill_ticket_id_input_fills_only_an_absent_input() {
        let wf = required_ticket_id_wf();
        let mut inputs = HashMap::new();
        fill_ticket_id_input(&make_wf(vec![]), &mut inputs, Some(T3711_ULID));
        assert!(inputs.is_empty(), "an undeclared input isn't filled");

        fill_ticket_id_input(&wf, &mut inputs, None);
        assert!(inputs.is_empty(), "no ticket fills nothing");

        fill_ticket_id_input(&wf, &mut inputs, Some(T3711_ULID));
        assert_eq!(inputs["ticket_id"], T3711_ULID);

        let mut explicit = HashMap::from([("ticket_id".to_string(), "42".to_string())]);
        fill_ticket_id_input(&wf, &mut explicit, Some(T3711_ULID));
        assert_eq!(explicit["ticket_id"], "42", "an explicit input wins");

        let mut empty = HashMap::from([("ticket_id".to_string(), String::new())]);
        fill_ticket_id_input(&wf, &mut empty, Some(T3711_ULID));
        assert_eq!(empty["ticket_id"], "", "an explicit empty input wins");
    }

    #[test]
    fn execute_standalone_linked_worktree_fills_required_ticket_id_input() {
        let db = seed_ticket_db(true);
        let mut params = make_standalone_params(db.path().to_path_buf(), None, None);
        params.worktree_id = Some("w1".into());
        params.workflow = required_ticket_id_wf();
        execute_workflow_standalone(&params).expect("a linked worktree fills ticket_id");
        let inputs = stored_inputs(db.path()).expect("run row");
        assert_eq!(inputs["ticket_id"], T3711_ULID);
        assert_eq!(run_ticket_column(db.path()).as_deref(), Some(T3711_ULID));
    }

    #[test]
    fn execute_standalone_caller_ticket_fills_required_ticket_id_input() {
        // The MCP path: the launcher passes the run's ticket, not the input.
        let db = seed_ticket_db(false);
        let mut params =
            make_standalone_params(db.path().to_path_buf(), Some(T3711_ULID.into()), None);
        params.workflow = required_ticket_id_wf();
        execute_workflow_standalone(&params).expect("the caller's ticket fills ticket_id");
        let inputs = stored_inputs(db.path()).expect("run row");
        assert_eq!(inputs["ticket_id"], T3711_ULID);
    }

    #[test]
    fn execute_standalone_unlinked_worktree_still_requires_ticket_id_input() {
        let db = seed_ticket_db(false);
        let mut params = make_standalone_params(db.path().to_path_buf(), None, None);
        params.worktree_id = Some("w1".into());
        params.workflow = required_ticket_id_wf();
        let err = execute_workflow_standalone(&params).unwrap_err();
        assert!(
            err.to_string()
                .contains("Missing required input: 'ticket_id'"),
            "got: {err}"
        );
        assert_eq!(row_count(db.path(), "workflow_runs"), 0);
    }

    fn row_count(db: &std::path::Path, table: &str) -> i64 {
        let conn = crate::db::open_database(db).unwrap();
        conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn execute_standalone_refuses_another_repos_ticket_id_before_any_row() {
        for linked in [false, true] {
            for spec in [FOREIGN_ULID, "other-repo#42"] {
                let db = seed_ticket_db(linked);
                let msg = run_on_w1(db.path(), Some(spec), false)
                    .unwrap_err()
                    .to_string();
                assert!(
                    msg.contains(&format!(
                        "ticket_id '{spec}' is other-repo#42 (\"Their thing\")"
                    )),
                    "linked {linked}: {msg}"
                );
                assert!(msg.contains("this run is in test-repo"), "got: {msg}");
                assert_eq!(row_count(db.path(), "workflow_runs"), 0);
                assert_eq!(row_count(db.path(), "agent_runs"), 0);
                assert_eq!(
                    worktree_link(db.path()).as_deref(),
                    linked.then_some(T3711_ULID)
                );
            }
        }
    }

    #[test]
    fn execute_standalone_dry_run_does_not_refuse_another_repos_ticket_id() {
        for linked in [false, true] {
            let db = seed_ticket_db(linked);
            run_on_w1(db.path(), Some(FOREIGN_ULID), true).expect("dry run");
        }
    }

    #[test]
    fn execute_standalone_cross_linked_worktree_refused_only_when_ticket_id_is_declared() {
        let run = |declared: bool| {
            let db = seed_ticket_db(false);
            link_w1(db.path(), FOREIGN_ULID);
            let mut params = make_standalone_params(db.path().to_path_buf(), None, None);
            params.worktree_id = Some("w1".into());
            if declared {
                params.workflow = ticket_id_wf();
            }
            let result = execute_workflow_standalone(&params).map(|_| ());
            (result, row_count(db.path(), "workflow_runs"))
        };

        let (result, rows) = run(true);
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("ticket is other-repo#42"), "got: {msg}");
        assert!(msg.contains("the run is in test-repo"), "got: {msg}");
        assert_eq!(rows, 0);

        let (result, rows) = run(false);
        result.expect("a workflow without a ticket_id input still runs");
        assert_eq!(rows, 1);
    }

    #[test]
    fn execute_standalone_child_run_does_not_refuse_another_repos_ticket() {
        let db = seed_ticket_db(false);
        link_w1(db.path(), FOREIGN_ULID);
        let mut params = make_standalone_params(db.path().to_path_buf(), None, None);
        params.worktree_id = Some("w1".into());
        params.depth = 1;
        params.workflow = ticket_id_wf();
        execute_workflow_standalone(&params).expect("child run");
        assert_eq!(run_ticket_column(db.path()).as_deref(), Some(FOREIGN_ULID));
    }

    const NEXT_ULID: &str = "01TESTTICKET0000000000000C";

    /// [`seed_ticket_db`] plus a second ticket of `test-repo`, #43 ([`NEXT_ULID`]).
    fn seed_two_ticket_db(linked: bool) -> TestDb {
        let db = seed_ticket_db(linked);
        crate::db::open_database(db.path())
            .unwrap()
            .execute(
                "INSERT INTO tickets (id, repo_id, source_type, source_id, title, body, state, labels, url, synced_at, raw_json) \
                 VALUES (?1, 'r1', 'github', '43', 'Next thing', '', 'open', '[]', '', \
                 '2024-01-01T00:00:00Z', '{}')",
                [NEXT_ULID],
            )
            .unwrap();
        db
    }

    fn assert_no_rows(db: &std::path::Path, ctx: &str) {
        assert_eq!(row_count(db, "workflow_runs"), 0, "{ctx}");
        assert_eq!(row_count(db, "agent_runs"), 0, "{ctx}");
    }

    #[test]
    fn execute_standalone_refuses_another_ticket_id_on_a_linked_worktree() {
        for spec in [NEXT_ULID, "43", "#43", "test-repo#43"] {
            let db = seed_two_ticket_db(true);
            let msg = run_on_w1(db.path(), Some(spec), false)
                .unwrap_err()
                .to_string();
            assert!(
                msg.contains(&format!(
                    "ticket_id '{spec}' names test-repo#43 (\"Next thing\")"
                )),
                "spec {spec}: {msg}"
            );
            assert!(
                msg.contains("this run's ticket is test-repo#42 (\"Fix the thing\")"),
                "spec {spec}: {msg}"
            );
            assert!(msg.contains("worktree 'feat-test'"), "spec {spec}: {msg}");
            assert_no_rows(db.path(), spec);
            assert_eq!(worktree_link(db.path()).as_deref(), Some(T3711_ULID));
        }
    }

    #[test]
    fn execute_standalone_checks_ticket_source_id_input_against_the_run_ticket() {
        let run = |v: &str| {
            let db = seed_two_ticket_db(true);
            let mut params = make_standalone_params(db.path().to_path_buf(), None, None);
            params.worktree_id = Some("w1".into());
            params.inputs.insert("ticket_source_id".into(), v.into());
            (execute_workflow_standalone(&params).map(|_| ()), db)
        };

        let (result, db) = run("43");
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("ticket_source_id '43' names test-repo#43"),
            "got: {msg}"
        );
        assert!(msg.contains("test-repo#42"), "got: {msg}");
        assert_no_rows(db.path(), "ticket_source_id 43");

        for v in ["42", "#42", "test-repo#42"] {
            let (result, db) = run(v);
            result.unwrap_or_else(|e| panic!("ticket_source_id {v}: {e}"));
            assert_eq!(row_count(db.path(), "workflow_runs"), 1, "{v}");
        }
    }

    #[test]
    fn execute_standalone_refuses_another_ticket_id_than_the_callers() {
        // `--ticket` or a queue item: the caller's ticket, on an unlinked worktree.
        let db = seed_two_ticket_db(false);
        let mut params =
            make_standalone_params(db.path().to_path_buf(), Some(T3711_ULID.into()), None);
        params.inputs.insert("ticket_id".into(), "43".into());
        let msg = execute_workflow_standalone(&params)
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(msg.contains("names test-repo#43"), "got: {msg}");
        assert!(msg.contains("test-repo#42"), "got: {msg}");
        assert!(
            msg.contains("the ticket the run was started for"),
            "got: {msg}"
        );
        assert_no_rows(db.path(), "caller ticket");
        assert_eq!(worktree_link(db.path()), None);
    }

    #[test]
    fn execute_standalone_refuses_an_unknown_ticket_id_on_a_linked_worktree() {
        let db = seed_two_ticket_db(true);
        let msg = run_on_w1(db.path(), Some("999"), false)
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("ticket_id '999' names no known ticket"),
            "got: {msg}"
        );
        assert!(msg.contains("test-repo#42"), "got: {msg}");
        assert_no_rows(db.path(), "unknown spec");
    }

    #[test]
    fn execute_standalone_dry_run_and_child_run_keep_another_ticket_id() {
        let db = seed_two_ticket_db(true);
        run_on_w1(db.path(), Some("43"), true).expect("dry run");
        assert_eq!(row_count(db.path(), "workflow_runs"), 1);

        let db = seed_two_ticket_db(true);
        let mut params = make_standalone_params(db.path().to_path_buf(), None, None);
        params.worktree_id = Some("w1".into());
        params.depth = 1;
        params.inputs.insert("ticket_id".into(), NEXT_ULID.into());
        execute_workflow_standalone(&params).expect("child run");
        let inputs = stored_inputs(db.path()).expect("run row");
        assert_eq!(inputs["ticket_id"], NEXT_ULID);
        assert_eq!(run_ticket_column(db.path()).as_deref(), Some(T3711_ULID));
    }

    #[test]
    fn execute_standalone_dry_run_resolves_ticket_but_does_not_link() {
        let db = seed_ticket_db(false);
        run_on_w1(db.path(), Some("42"), true).expect("dry run");
        let inputs = stored_inputs(db.path()).expect("run row");
        assert_eq!(inputs["ticket_id"], T3711_ULID);
        assert_eq!(inputs["ticket_source_id"], "42");
        assert_eq!(worktree_link(db.path()), None, "a dry run links nothing");
    }

    // -------------------------------------------------------------------------
    // resume_workflow — from_step not-found and ephemeral PR run
    // -------------------------------------------------------------------------

    fn make_resume_input<'a>(
        config: &'a crate::config::Config,
        run_id: &'a str,
        from_step: Option<&'a str>,
        db_path: std::path::PathBuf,
    ) -> WorkflowResumeInput<'a> {
        make_resume_input_with_restart(config, run_id, from_step, db_path, false)
    }

    fn make_resume_input_with_restart<'a>(
        config: &'a crate::config::Config,
        run_id: &'a str,
        from_step: Option<&'a str>,
        db_path: std::path::PathBuf,
        restart: bool,
    ) -> WorkflowResumeInput<'a> {
        WorkflowResumeInput {
            usage_admission: Default::default(),
            config,
            workflow_run_id: run_id,
            model: None,
            runtime: None,
            from_step,
            restart,
            conductor_bin_dir: None,
            branch_build: None,
            event_sinks: vec![],
            db_path: Some(db_path),
            shutdown: None,
        }
    }

    #[test]
    fn resume_workflow_from_step_not_found_returns_err() {
        let db_file = TestDb::new();
        let run_id = {
            let conn = crate::test_helpers::open_test_db_file(db_file.path());
            crate::test_helpers::insert_test_repo(&conn, "r1", "test-repo", "/tmp/repo");
            crate::test_helpers::insert_test_worktree(&conn, "w1", "r1", "feat-test", "/tmp");
            let parent = crate::agent::AgentManager::new(&conn)
                .create_run(Some("w1"), "workflow", None)
                .unwrap();
            let run = crate::workflow::create_workflow_run(
                &conn,
                "test-wf",
                Some("w1"),
                &parent.id,
                false,
                "manual",
                None,
            )
            .unwrap();
            conn.execute(
                "UPDATE workflow_runs SET status = 'failed' WHERE id = ?1",
                rusqlite::params![run.id],
            )
            .unwrap();
            run.id.clone()
        };

        let config = crate::config::Config::default();
        let input = make_resume_input(
            &config,
            &run_id,
            Some("no-such-step"),
            db_file.path().to_path_buf(),
        );
        let err = resume_workflow(&input).unwrap_err();
        assert!(
            err.to_string().contains("not found"),
            "expected 'not found' error, got: {err}"
        );
    }

    #[test]
    fn resume_workflow_ephemeral_pr_run_returns_err() {
        let db_file = TestDb::new();
        let run_id = {
            let conn = crate::test_helpers::open_test_db_file(db_file.path());
            // Ephemeral runs have no worktree/repo/ticket — only an agent parent.
            let parent = crate::agent::AgentManager::new(&conn)
                .create_run(None, "workflow", None)
                .unwrap();
            let run = crate::workflow::create_workflow_run_with_targets(
                &conn, "test-wf", None, // worktree_id
                None, // ticket_id
                None, // repo_id
                &parent.id, false, "manual", None, None, None,
            )
            .unwrap();
            conn.execute(
                "UPDATE workflow_runs SET status = 'failed' WHERE id = ?1",
                rusqlite::params![run.id],
            )
            .unwrap();
            run.id.clone()
        };

        let config = crate::config::Config::default();
        let input = make_resume_input(&config, &run_id, None, db_file.path().to_path_buf());
        let err = resume_workflow(&input).unwrap_err();
        assert!(
            err.to_string().contains("ephemeral"),
            "expected 'ephemeral' error, got: {err}"
        );
    }

    #[test]
    fn execute_standalone_run_id_notify_populated() {
        // With no worktree/ticket/repo IDs, the function runs an empty workflow trivially
        // (no steps → immediate success). This documents that run_id_notify is populated
        // immediately after the workflow run record is created, before any engine work.
        let db_file = TestDb::new();
        crate::test_helpers::seed_test_db_file(db_file.path());

        let notify: crate::workflow::types::RunIdSlot =
            std::sync::Arc::new((std::sync::Mutex::new(None), std::sync::Condvar::new()));
        let params = make_standalone_params(
            db_file.path().to_path_buf(),
            None,
            Some(std::sync::Arc::clone(&notify)),
        );
        let _ = execute_workflow_standalone(&params);

        let (lock, _) = notify.as_ref();
        let slot = lock.lock().unwrap();
        assert!(
            slot.is_some(),
            "run_id_notify slot must be populated before any engine work"
        );
    }

    // -------------------------------------------------------------------------
    // execute_workflow_standalone — happy path
    // -------------------------------------------------------------------------

    #[test]
    fn execute_workflow_standalone_happy_path_succeeds_and_persists_run() {
        // An empty workflow (no steps, no targets) completes immediately.
        // Verifies: validation passes, DB run record is created and reaches
        // "completed" state, and the engine returns all_succeeded=true.
        let db_file = TestDb::new();
        crate::test_helpers::seed_test_db_file(db_file.path());

        let params = make_standalone_params(db_file.path().to_path_buf(), None, None);
        let result = execute_workflow_standalone(&params)
            .expect("empty workflow should complete without error");
        assert!(
            result.all_succeeded,
            "empty workflow must complete with all_succeeded=true"
        );

        let conn = crate::db::open_database(db_file.path()).unwrap();
        let status: String = conn
            .query_row("SELECT status FROM workflow_runs LIMIT 1", [], |r| r.get(0))
            .expect("workflow run must be persisted in the database");
        assert_eq!(
            status, "completed",
            "workflow run status must be 'completed' after a successful empty-workflow run"
        );
    }

    #[test]
    fn execute_workflow_standalone_inputs_are_persisted() {
        // Verify that caller-supplied inputs are written to the DB before the
        // engine executes, so restarts and resumes can read them back.
        // Defaults are also applied at run start; this test supplies a value directly.
        let db_file = TestDb::new();
        crate::test_helpers::seed_test_db_file(db_file.path());

        let mut params = make_standalone_params(db_file.path().to_path_buf(), None, None);
        params
            .inputs
            .insert("env".to_string(), "staging".to_string());

        execute_workflow_standalone(&params).expect("empty workflow should succeed");

        let conn = crate::db::open_database(db_file.path()).unwrap();
        let inputs_json: String = conn
            .query_row("SELECT inputs FROM workflow_runs LIMIT 1", [], |r| r.get(0))
            .expect("workflow run must be persisted");
        let inputs: HashMap<String, String> = serde_json::from_str(&inputs_json).unwrap();
        assert_eq!(
            inputs.get("env").map(String::as_str),
            Some("staging"),
            "caller-supplied input values must be persisted to the DB before engine executes"
        );
    }

    fn stored_inputs(db: &std::path::Path) -> Option<HashMap<String, String>> {
        let conn = crate::db::open_database(db).unwrap();
        conn.query_row("SELECT inputs FROM workflow_runs LIMIT 1", [], |r| {
            r.get::<_, String>(0)
        })
        .ok()
        .map(|j| serde_json::from_str(&j).unwrap())
    }

    #[test]
    fn execute_workflow_standalone_applies_and_stores_defaults() {
        let db_file = TestDb::new();
        crate::test_helpers::seed_test_db_file(db_file.path());
        let mut params = make_standalone_params(db_file.path().to_path_buf(), None, None);
        params.workflow = make_wf(vec![
            input_decl("mode", false, InputType::String, Some("fast")),
            input_decl("flag", false, InputType::Boolean, None),
            input_decl("keep", false, InputType::String, Some("d")),
        ]);
        params.inputs.insert("keep".into(), "mine".into());
        execute_workflow_standalone(&params).expect("run");
        let inputs = stored_inputs(db_file.path()).expect("run row");
        assert_eq!(inputs.get("mode").map(String::as_str), Some("fast"));
        assert_eq!(inputs.get("flag").map(String::as_str), Some("false"));
        assert_eq!(inputs.get("keep").map(String::as_str), Some("mine"));
    }

    #[test]
    fn execute_workflow_standalone_missing_required_input_creates_no_run() {
        let db_file = TestDb::new();
        crate::test_helpers::seed_test_db_file(db_file.path());
        let mut params = make_standalone_params(db_file.path().to_path_buf(), None, None);
        params.workflow = make_wf(vec![input_decl("must", true, InputType::String, None)]);
        let err = execute_workflow_standalone(&params).unwrap_err();
        assert!(err.to_string().contains("Missing required input"));
        assert!(stored_inputs(db_file.path()).is_none());
    }

    // -------------------------------------------------------------------------
    // resume_workflow_standalone — error and success paths
    // -------------------------------------------------------------------------

    fn make_resume_standalone(
        run_id: &str,
        from_step: Option<String>,
        restart: bool,
        db_path: std::path::PathBuf,
    ) -> crate::workflow::types::WorkflowResumeStandalone {
        crate::workflow::types::WorkflowResumeStandalone {
            usage_admission: Default::default(),
            config: crate::config::Config::default(),
            workflow_run_id: run_id.to_string(),
            model: None,
            runtime: None,
            from_step,
            restart,
            db_path: Some(db_path),
            conductor_bin_dir: None,
            branch_build: None,
            shutdown: None,
            event_sinks: vec![],
        }
    }

    fn insert_failed_run_with_repo(
        conn: &rusqlite::Connection,
        snapshot_json: Option<&str>,
    ) -> String {
        crate::test_helpers::insert_test_repo(conn, "r1", "test-repo", "/tmp");
        let parent = crate::agent::AgentManager::new(conn)
            .create_run(None, "workflow", None)
            .unwrap();
        let run = crate::workflow::create_workflow_run_with_targets(
            conn,
            "test-wf",
            None,
            None,
            Some("r1"),
            &parent.id,
            false,
            "manual",
            snapshot_json,
            None,
            None,
        )
        .unwrap();
        conn.execute(
            "UPDATE workflow_runs SET status = 'failed' WHERE id = ?1",
            rusqlite::params![run.id],
        )
        .unwrap();
        run.id.clone()
    }

    #[test]
    fn resume_workflow_standalone_missing_run_returns_err() {
        let db_file = TestDb::new();
        crate::test_helpers::seed_test_db_file(db_file.path());

        let params =
            make_resume_standalone("no-such-run-id", None, false, db_file.path().to_path_buf());
        let err = resume_workflow_standalone(&params).unwrap_err();
        assert!(
            err.to_string().contains("not found"),
            "expected 'not found' error, got: {err}"
        );
    }

    #[test]
    fn resume_workflow_standalone_missing_snapshot_returns_err() {
        let db_file = TestDb::new();
        let run_id = {
            let conn = crate::test_helpers::open_test_db_file(db_file.path());
            insert_failed_run_with_repo(&conn, None) // no definition_snapshot
        };

        let params = make_resume_standalone(&run_id, None, false, db_file.path().to_path_buf());
        let err = resume_workflow_standalone(&params).unwrap_err();
        assert!(
            err.to_string().contains("no definition snapshot"),
            "expected 'no definition snapshot' error, got: {err}"
        );
    }

    #[test]
    fn resume_workflow_standalone_success_with_empty_workflow() {
        // A failed run whose snapshot encodes an empty workflow (no steps) resumes
        // immediately to completion. Validates the full setup → FlowEngine.resume()
        // path without any external subprocess or agent.
        let db_file = TestDb::new();
        let snapshot = serde_json::to_string(&make_wf(vec![])).unwrap();
        let run_id = {
            let conn = crate::test_helpers::open_test_db_file(db_file.path());
            insert_failed_run_with_repo(&conn, Some(&snapshot))
        };

        let params = make_resume_standalone(&run_id, None, false, db_file.path().to_path_buf());
        let result =
            resume_workflow_standalone(&params).expect("resume of empty workflow must succeed");
        assert!(
            result.all_succeeded,
            "resumed empty workflow must complete with all_succeeded=true"
        );
    }

    #[test]
    fn resume_workflow_standalone_fills_missing_defaults_and_stores_them() {
        let db_file = TestDb::new();
        let snapshot = serde_json::to_string(&make_wf(vec![input_decl(
            "auto_rereview",
            false,
            InputType::String,
            Some("true"),
        )]))
        .unwrap();
        let run_id = {
            let conn = crate::test_helpers::open_test_db_file(db_file.path());
            insert_failed_run_with_repo(&conn, Some(&snapshot))
        };
        let params = make_resume_standalone(&run_id, None, false, db_file.path().to_path_buf());
        resume_workflow_standalone(&params).expect("resume must succeed");
        let inputs = stored_inputs(db_file.path()).expect("run row");
        assert_eq!(
            inputs.get("auto_rereview").map(String::as_str),
            Some("true")
        );
    }

    #[test]
    fn resume_workflow_standalone_refuses_a_dismissed_run() {
        let db_file = TestDb::new();
        let snapshot = serde_json::to_string(&make_wf(vec![])).unwrap();
        let run_id = {
            let conn = crate::test_helpers::open_test_db_file(db_file.path());
            let id = insert_failed_run_with_repo(&conn, Some(&snapshot));
            crate::workflow::dismiss_run(&conn, &id, true).unwrap();
            id
        };

        let params = make_resume_standalone(&run_id, None, false, db_file.path().to_path_buf());
        let err = resume_workflow_standalone(&params).unwrap_err();
        assert!(
            err.to_string()
                .contains(&format!("conductor workflow dismiss {run_id} --undo")),
            "the refusal must say how to undo the dismissal, got: {err}"
        );

        let conn = crate::db::open_database(db_file.path()).unwrap();
        let run = crate::workflow::get_workflow_run(&conn, &run_id)
            .unwrap()
            .unwrap();
        assert_eq!(run.status, WorkflowRunStatus::Failed, "nothing was reset");
        assert!(run.dismissed);

        // Once undone, the same run resumes.
        crate::workflow::dismiss_run(&conn, &run_id, false).unwrap();
        drop(conn);
        resume_workflow_standalone(&params).expect("an undismissed run resumes");
    }

    #[test]
    fn resume_workflow_standalone_refuses_a_refused_run() {
        let db_file = TestDb::new();
        let snapshot = serde_json::to_string(&make_wf(vec![])).unwrap();
        let run_id = {
            let conn = crate::test_helpers::open_test_db_file(db_file.path());
            let id = insert_failed_run_with_repo(&conn, Some(&snapshot));
            conn.execute(
                "UPDATE workflow_runs SET status = 'stopped', \
                 error = 'refused: QA merges release PRs' WHERE id = ?1",
                rusqlite::params![id],
            )
            .unwrap();
            id
        };

        let params = make_resume_standalone(&run_id, None, false, db_file.path().to_path_buf());
        let err = resume_workflow_standalone(&params).unwrap_err();
        assert!(
            err.to_string()
                .contains("refused on purpose: QA merges release PRs"),
            "the refusal must name the reason, got: {err}"
        );

        let conn = crate::db::open_database(db_file.path()).unwrap();
        let run = crate::workflow::get_workflow_run(&conn, &run_id)
            .unwrap()
            .unwrap();
        assert_eq!(run.status, WorkflowRunStatus::Stopped, "nothing was reset");
    }

    #[test]
    fn dismissed_run_refusal_only_for_a_dismissed_run() {
        let conn = crate::test_helpers::create_test_conn();
        let id = insert_failed_run_with_repo(&conn, None);
        let run = crate::workflow::get_workflow_run(&conn, &id)
            .unwrap()
            .unwrap();
        assert_eq!(dismissed_run_refusal(&run), None);
        let run = crate::workflow::dismiss_run(&conn, &id, true).unwrap();
        let refusal = dismissed_run_refusal(&run).expect("dismissed run is refused");
        assert!(refusal.contains(&format!("conductor workflow dismiss {id} --undo")));
    }

    #[test]
    fn resume_workflow_standalone_with_restart_true_succeeds() {
        let db_file = TestDb::new();
        let snapshot = serde_json::to_string(&make_wf(vec![])).unwrap();
        let run_id = {
            let conn = crate::test_helpers::open_test_db_file(db_file.path());
            insert_failed_run_with_repo(&conn, Some(&snapshot))
        };

        let params = make_resume_standalone(&run_id, None, true, db_file.path().to_path_buf());
        let result =
            resume_workflow_standalone(&params).expect("restart of empty workflow must succeed");
        assert!(
            result.all_succeeded,
            "restarted empty workflow must complete with all_succeeded=true"
        );
    }

    // -------------------------------------------------------------------------
    // resume_workflow — happy path with worktree and repo-id targets
    // -------------------------------------------------------------------------

    #[test]
    fn resume_workflow_happy_path_with_repo_id() {
        // Verifies the full resume_workflow flow: DB resets, FlowEngine.resume()
        // call, and final completed status. Uses a repo-based run (worktree_id=None)
        // so no worktree filesystem access is required.
        let db_file = TestDb::new();
        let snapshot = serde_json::to_string(&make_wf(vec![])).unwrap();
        let run_id = {
            let conn = crate::test_helpers::open_test_db_file(db_file.path());
            insert_failed_run_with_repo(&conn, Some(&snapshot))
        };

        let config = crate::config::Config::default();
        let input = make_resume_input(&config, &run_id, None, db_file.path().to_path_buf());
        let result = resume_workflow(&input).expect("resume of empty workflow must succeed");
        assert!(
            result.all_succeeded,
            "resumed empty workflow must complete with all_succeeded=true"
        );

        let conn = crate::db::open_database(db_file.path()).unwrap();
        let status: String = conn
            .query_row(
                "SELECT status FROM workflow_runs WHERE id = ?1",
                rusqlite::params![run_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            status, "completed",
            "workflow run must reach 'completed' status after successful resume"
        );
    }

    #[test]
    fn resume_workflow_happy_path_with_worktree() {
        // Verifies resume when the run has a worktree_id. The worktree path
        // `/tmp` exists so no fallback to repo root is needed, and the empty
        // workflow completes without any step execution.
        let db_file = TestDb::new();
        let snapshot = serde_json::to_string(&make_wf(vec![])).unwrap();
        let run_id = {
            let conn = crate::test_helpers::open_test_db_file(db_file.path());
            // insert_test_repo / insert_test_worktree use "/tmp" paths that exist.
            crate::test_helpers::insert_test_repo(&conn, "r1", "test-repo", "/tmp");
            crate::test_helpers::insert_test_worktree(&conn, "w1", "r1", "feat-test", "/tmp");
            let parent = crate::agent::AgentManager::new(&conn)
                .create_run(Some("w1"), "workflow", None)
                .unwrap();
            let run = crate::workflow::create_workflow_run(
                &conn,
                "test-wf",
                Some("w1"),
                &parent.id,
                false,
                "manual",
                Some(&snapshot),
            )
            .unwrap();
            conn.execute(
                "UPDATE workflow_runs SET status = 'failed' WHERE id = ?1",
                rusqlite::params![run.id],
            )
            .unwrap();
            run.id.clone()
        };

        let config = crate::config::Config::default();
        let input = make_resume_input(&config, &run_id, None, db_file.path().to_path_buf());
        let result = resume_workflow(&input).expect("resume with worktree must succeed");
        assert!(
            result.all_succeeded,
            "resumed empty workflow must complete with all_succeeded=true"
        );
    }

    #[test]
    fn resume_workflow_with_restart_resets_all_steps() {
        // With restart=true, resume_workflow clears all steps, then runs the
        // engine from scratch. For an empty workflow this is a no-op, but the
        // function must still return Ok.
        let db_file = TestDb::new();
        let snapshot = serde_json::to_string(&make_wf(vec![])).unwrap();
        let run_id = {
            let conn = crate::test_helpers::open_test_db_file(db_file.path());
            insert_failed_run_with_repo(&conn, Some(&snapshot))
        };

        let config = crate::config::Config::default();
        let input = make_resume_input_with_restart(
            &config,
            &run_id,
            None,
            db_file.path().to_path_buf(),
            true,
        );
        let result = resume_workflow(&input).expect("restart of empty workflow must succeed");
        assert!(
            result.all_succeeded,
            "restarted empty workflow must complete with all_succeeded=true"
        );
    }

    // -------------------------------------------------------------------------
    // LeaseLost subprocess cleanup path
    // -------------------------------------------------------------------------

    /// The LeaseLost handlers in execute_workflow_standalone and resume_workflow
    /// call lock_shared() + terminate_subprocesses(). Test that this cleanup
    /// sequence completes without error using the same pattern as the handler.
    #[cfg(unix)]
    #[test]
    fn lease_lost_cleanup_terminate_subprocesses_tolerate_esrch() {
        use std::sync::{Arc, Mutex};

        let db_file = TestDb::new();
        let wf_run_id = {
            let conn = crate::test_helpers::open_test_db_file(db_file.path());
            let agent_mgr = crate::agent::AgentManager::new(&conn);
            let parent = agent_mgr.create_run(None, "workflow", None).unwrap();
            let run = crate::workflow::create_workflow_run(
                &conn, "test-wf", None, &parent.id, false, "manual", None,
            )
            .unwrap();
            // Seed a running step with a dead PID — terminate_subprocesses must
            // tolerate ESRCH without propagating an error.
            conn.execute(
                "INSERT INTO workflow_run_steps \
                 (id, workflow_run_id, step_name, role, position, status, iteration, subprocess_pid) \
                 VALUES ('step-ll', ?1, 'script', 'script', 0, 'running', 0, 99999)",
                rusqlite::params![run.id],
            )
            .unwrap();
            run.id.clone()
        };

        // Reopen via a shared_conn (as the coordinator does) and run the same
        // lock_shared() + terminate_subprocesses() sequence as the LeaseLost handler.
        let conn2 = crate::db::open_database(db_file.path()).unwrap();
        let shared = Arc::new(Mutex::new(conn2));
        let guard = lock_shared(&shared).expect("mutex must not be poisoned");
        let result = crate::workflow::terminate_subprocesses(&guard, &wf_run_id, None);
        assert!(
            result.is_ok(),
            "LeaseLost cleanup path must tolerate ESRCH: {result:?}"
        );
    }

    /// lock_shared returns Err on a poisoned mutex. The fixed LeaseLost handler
    /// uses a match so the Err arm logs a warning without panicking.
    #[test]
    fn lease_lost_cleanup_poisoned_mutex_returns_err() {
        use std::sync::{Arc, Mutex};

        let db_file = TestDb::new();
        let conn = crate::test_helpers::open_test_db_file(db_file.path());
        let shared: Arc<Mutex<rusqlite::Connection>> = Arc::new(Mutex::new(conn));

        // Poison the mutex by panicking while holding the lock.
        let shared_clone = Arc::clone(&shared);
        let _ = std::panic::catch_unwind(move || {
            let _guard = shared_clone.lock().unwrap();
            panic!("poison the mutex");
        });

        // lock_shared on a poisoned mutex must return Err (not panic) so that
        // the LeaseLost Err arm can log and proceed.
        let result = lock_shared(&shared);
        assert!(
            result.is_err(),
            "lock_shared on poisoned mutex must return Err"
        );
    }
}

#[cfg(test)]
mod usage_admission_tests {
    use super::*;
    use crate::test_helpers::t0;
    use crate::usage::admission::AdmissionReason;
    use crate::workflow::UsageAdmission;

    fn agent_def() -> WorkflowDef {
        runkon_flow::dsl::parse_workflow_str(
            r#"workflow wf {
                meta { trigger = "manual" targets = ["worktree"] }
                call reviewer
            }"#,
            "<test>",
        )
        .expect("agent workflow should parse")
    }

    /// A reading at 89% (5-hour) that resets in 5 hours, with `probe = false`,
    /// and no run history, so the default size ($5 x 2.5 = 12.5 points) pushes
    /// the projection over 90%.
    fn nearly_full() -> (Connection, Config) {
        let conn = crate::test_helpers::create_test_conn();
        let now = t0();
        let reset = (now + chrono::Duration::hours(5)).timestamp();
        let reading = crate::usage::parse_rate_limit_event(&serde_json::json!({
            "type": "rate_limit_event",
            "rate_limit_info": {"status": "allowed", "unifiedWindows": {
                "five_hour": {"utilization": 0.89, "resetsAt": reset},
                "seven_day": {"utilization": 0.10, "resetsAt": reset + 400_000}}}
        }))
        .unwrap();
        crate::usage::record_reading(&conn, None, &reading, now).unwrap();
        let mut config = Config::default();
        config.usage.probe = false;
        (conn, config)
    }

    fn check(
        conn: &Connection,
        config: &Config,
        mode: &UsageAdmission,
    ) -> Result<Option<crate::usage::admission::AdmissionDecision>> {
        usage_admission_for_at(conn, config, mode, &agent_def(), None, "/tmp", "/tmp", t0())
    }

    #[test]
    fn check_refuses_when_the_projection_is_over_the_threshold() {
        let (conn, config) = nearly_full();
        let err = check(&conn, &config, &UsageAdmission::Check { force: false }).unwrap_err();
        match err {
            ConductorError::UsageAdmissionRefused(d) => {
                assert_eq!(d.reason, AdmissionReason::FiveHourOver);
                assert!(!d.admitted);
            }
            other => panic!("expected a refusal, got {other}"),
        }
    }

    #[test]
    fn force_admits_and_marks_the_decision_forced() {
        let (conn, config) = nearly_full();
        let d = check(&conn, &config, &UsageAdmission::Check { force: true })
            .unwrap()
            .expect("a decision");
        assert!(d.admitted && d.forced);
    }

    #[test]
    fn skip_never_checks_and_admitted_passes_the_decision_through() {
        let (conn, config) = nearly_full();
        assert!(check(&conn, &config, &UsageAdmission::Skip)
            .unwrap()
            .is_none());
        let forced = check(&conn, &config, &UsageAdmission::Check { force: true })
            .unwrap()
            .unwrap();
        let passed = check(
            &conn,
            &config,
            &UsageAdmission::Admitted(Box::new(forced.clone())),
        )
        .unwrap();
        assert_eq!(passed, Some(forced));
    }

    #[test]
    fn a_workflow_without_agent_steps_is_admitted_even_when_full() {
        let (conn, config) = nearly_full();
        let def = runkon_flow::dsl::parse_workflow_str(
            r#"workflow wf { meta { trigger = "manual" targets = ["worktree"] } }"#,
            "<test>",
        )
        .unwrap();
        let d = usage_admission_for_at(
            &conn,
            &config,
            &UsageAdmission::Check { force: false },
            &def,
            None,
            "/tmp",
            "/tmp",
            t0(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(d.reason, AdmissionReason::NoAgentSteps);
    }

    // -------------------------------------------------------------------------
    // refresh_run_ticket (#3883)
    // -------------------------------------------------------------------------

    const OLD_CRITERION: &str = "- [ ] old criterion";
    const NEW_CRITERION: &str = "- [ ] edited criterion";

    /// A repo `r1` with a stored ticket #42 whose body holds the old criterion, and a
    /// `github` issue source when `with_source`.
    fn refresh_fixture(with_source: bool) -> (Connection, crate::tickets::Ticket) {
        let conn = crate::test_helpers::create_test_conn();
        crate::test_helpers::insert_test_repo(&conn, "r1", "test-repo", "/tmp/repo");
        if with_source {
            crate::issue_source::IssueSourceManager::new(&conn)
                .add("r1", "github", r#"{"owner":"o","repo":"r"}"#, "test-repo")
                .unwrap();
        }
        let mut input = crate::test_helpers::make_ticket("42", "Fix bug");
        input.body = OLD_CRITERION.to_string();
        input.raw_json = Some(serde_json::json!({ "body": OLD_CRITERION }).to_string());
        let syncer = crate::tickets::TicketSyncer::new(&conn);
        syncer.upsert_tickets("r1", &[input]).unwrap();
        let ticket = syncer.list_by_source_id("42").unwrap().remove(0);
        (conn, ticket)
    }

    #[test]
    fn refresh_run_ticket_uses_the_edited_issue() {
        let (conn, ticket) = refresh_fixture(true);
        let id = ticket.id.clone();
        let refreshed = refresh_run_ticket(&conn, ticket, |ts, source_id| {
            assert!(matches!(ts, crate::ticket_source::TicketSource::GitHub(_)));
            assert_eq!(source_id, "42");
            let mut input = crate::test_helpers::make_ticket("42", "Fix bug");
            input.body = NEW_CRITERION.to_string();
            input.raw_json = Some(serde_json::json!({ "body": NEW_CRITERION }).to_string());
            Ok(input)
        });
        let TicketRefresh::Fresh(fresh) = refreshed else {
            panic!("expected a fresh ticket, got {refreshed:?}");
        };
        assert_eq!(fresh.id, id, "the upsert keeps the ticket's ID");
        assert_eq!(fresh.body, NEW_CRITERION);

        let stored = crate::tickets::TicketSyncer::new(&conn)
            .get_by_id(&id)
            .unwrap();
        assert_eq!(stored.body, NEW_CRITERION, "the stored row is updated");

        let mut inputs = HashMap::new();
        inject_ticket_variables(&fresh, &mut inputs);
        assert_eq!(inputs["ticket_body"], NEW_CRITERION);
        assert!(inputs["ticket_raw_json"].contains("edited criterion"));
        assert!(!inputs["ticket_raw_json"].contains("old criterion"));
    }

    #[test]
    #[tracing_test::traced_test]
    fn refresh_run_ticket_falls_back_to_the_stored_copy_when_the_fetch_fails() {
        let (conn, ticket) = refresh_fixture(true);
        let refreshed = refresh_run_ticket(&conn, ticket.clone(), |_, _| {
            Err(ConductorError::TicketSync(
                "error connecting to api.github.com\ncheck your internet connection".into(),
            ))
        });
        let TicketRefresh::Stored {
            ticket: kept,
            reason,
        } = refreshed
        else {
            panic!("expected the stored copy, got {refreshed:?}");
        };
        assert!(
            reason.contains("error connecting to api.github.com"),
            "reason: {reason}"
        );
        assert!(!reason.contains('\n'), "the reason is one line: {reason}");
        assert_eq!(kept.body, OLD_CRITERION);

        let mut inputs = HashMap::new();
        inject_ticket_variables(&kept, &mut inputs);
        assert_eq!(inputs["ticket_body"], OLD_CRITERION);
        assert!(inputs["ticket_raw_json"].contains("old criterion"));

        // The wrapper the run start calls logs why and how old the copy is.
        let used = refresh_and_log_run_ticket(&conn, ticket.clone(), |_, _| {
            Err(ConductorError::TicketSync("gh: HTTP 502".into()))
        });
        assert_eq!(used.body, OLD_CRITERION);
        assert!(logs_contain("Could not refresh ticket"));
        assert!(logs_contain("gh: HTTP 502"));
        assert!(logs_contain(&format!("synced at {}", ticket.synced_at)));
    }

    #[test]
    fn refresh_run_ticket_without_a_matching_source_keeps_the_stored_copy() {
        let (conn, ticket) = refresh_fixture(false);
        let refreshed = refresh_run_ticket(&conn, ticket, |_, _| {
            panic!("the fetcher must not run without an issue source")
        });
        let TicketRefresh::Stored {
            ticket: kept,
            reason,
        } = refreshed
        else {
            panic!("expected the stored copy, got {refreshed:?}");
        };
        assert!(
            reason.contains("no github issue source"),
            "reason: {reason}"
        );
        assert_eq!(kept.body, OLD_CRITERION);
    }
}

/// `[queue] give_back_slot_after` on the runs (#4152).
#[cfg(test)]
mod long_tool_calls_tests {
    use super::*;
    use runkon_flow::LongToolCalls;
    use std::time::Duration;

    fn write_pipeline_toml(root: &std::path::Path, body: &str) {
        std::fs::create_dir_all(root.join(".conductor")).unwrap();
        std::fs::write(root.join(".conductor/pipeline.toml"), body).unwrap();
    }

    #[test]
    fn a_root_run_reads_the_setting_and_keeps_its_place_without_it() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            run_long_tool_calls(dir.path(), dir.path(), "r"),
            LongToolCalls::Hold
        );
        write_pipeline_toml(dir.path(), "[queue]\ngive_back_slot_after = \"2m\"\n");
        assert_eq!(
            run_long_tool_calls(dir.path(), dir.path(), "r"),
            LongToolCalls::GiveBackAfter(Duration::from_secs(120))
        );
    }

    /// A file that went bad after the run started, as at a resume: the run goes on, holding its
    /// place.
    #[test]
    fn a_file_that_cannot_be_read_keeps_the_place() {
        let dir = tempfile::tempdir().unwrap();
        write_pipeline_toml(dir.path(), "[queue]\ngive_back_slot_after = \"5s\"\n");
        assert_eq!(
            run_long_tool_calls(dir.path(), dir.path(), "r"),
            LongToolCalls::Hold
        );
        write_pipeline_toml(dir.path(), "[queue\n");
        assert_eq!(
            run_long_tool_calls(dir.path(), dir.path(), "r"),
            LongToolCalls::Hold
        );
    }

    fn parent_ctx(
        long_tool_calls: Option<LongToolCalls>,
    ) -> runkon_flow::engine::ChildWorkflowContext {
        use runkon_flow::events::EventSink;
        runkon_flow::engine::ChildWorkflowContext::new(
            Arc::new(runkon_flow::traits::run_context::NoopRunContext::with_vars(
                HashMap::new(),
            )) as Arc<dyn runkon_flow::traits::run_context::RunContext>,
            vec![],
            "parent-run".to_string(),
            None,
            runkon_flow::types::WorkflowExecConfig {
                long_tool_calls,
                ..Default::default()
            },
            HashMap::new(),
            Arc::<[Arc<dyn EventSink>]>::from(vec![]),
        )
    }

    /// A child, new or resumed, has its parent's setting, not the one of the file in its own
    /// directory.
    #[test]
    fn a_child_run_keeps_its_parents_setting() {
        let dir = tempfile::tempdir().unwrap();
        write_pipeline_toml(dir.path(), "[queue]\ngive_back_slot_after = \"2m\"\n");
        let conn = Arc::new(std::sync::Mutex::new(
            crate::test_helpers::create_test_conn(),
        ));
        let mut def = runkon_flow::dsl::parse_workflow_str(
            "workflow w {\n meta { trigger = \"manual\" targets = [\"worktree\"] }\n call a\n}\n",
            "<test>",
        )
        .unwrap();
        let tree_of = |parent_setting: Option<LongToolCalls>,
                       own: Option<LongToolCalls>,
                       def: &mut WorkflowDef| {
            let ctx = parent_ctx(parent_setting);
            let parent = ParentRun {
                ctx: &ctx,
                pools: None,
                places: RunPlaces::Queue,
            };
            let mut exec_config = runkon_flow::types::WorkflowExecConfig {
                long_tool_calls: own,
                ..Default::default()
            };
            tree_pools(
                &conn,
                dir.path(),
                "child-run",
                Some(&parent),
                def,
                &mut exec_config,
                &Config::default(),
                None,
                dir.path(),
                dir.path(),
            )
            .unwrap();
            exec_config.long_tool_calls
        };
        let thirty = LongToolCalls::GiveBackAfter(Duration::from_secs(30));
        // A resumed child: its exec config is built afresh.
        assert_eq!(tree_of(Some(thirty), None, &mut def), Some(thirty));
        assert_eq!(tree_of(None, None, &mut def), None);
        // A new child: its exec config is a copy of its parent's.
        assert_eq!(
            tree_of(
                Some(LongToolCalls::Hold),
                Some(LongToolCalls::Hold),
                &mut def
            ),
            Some(LongToolCalls::Hold)
        );
    }
}
