use conductor_core::queue::assignments::{AssignRequest, RunsChoice};
use conductor_core::queue::pools;
use conductor_core::queue::runner;
use conductor_core::queue::{
    self, AddIo, AddRequest, AddSource, Caller, GhMergeLookup, MergeLookup, RetryAction,
    RetryRequest,
};
use conductor_core::server_remotes::{self, RemoteStatusRequest};
use conductor_core::Conductor;
use rmcp::model::CallToolResult;
use serde_json::Value;

use crate::mcp::helpers::{
    anyhow_err, core_err, get_arg, get_arg_usize, get_bool_arg, get_list_arg, tool_err, tool_ok,
};

pub(super) fn tool_queue_status(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let options = StatusOptions {
        all: get_bool_arg(args, "all"),
        open: get_bool_arg(args, "open"),
        brief: get_bool_arg(args, "brief"),
        repos: list_arg!(args, "repo"),
        base: get_arg(args, "base").map(str::to_string),
    };
    match get_arg(args, "server") {
        Some(server) => remote_queue_status(server, options),
        None => queue_status(conductor, &options, &GhMergeLookup::new()),
    }
}

/// The queue of the connected server `server` (#4809): what `conductor queue status --server
/// --json` prints.
fn remote_queue_status(server: &str, options: StatusOptions) -> CallToolResult {
    let request = RemoteStatusRequest {
        repos: options.repos,
        base: options.base,
        brief: options.brief,
        all: options.all,
    };
    let dir = conductor_core::config::conductor_dir();
    match server_remotes::read_queue(dir, server, &request, chrono::Utc::now()) {
        Ok(queue) => match serde_json::to_string_pretty(&queue.json) {
            Ok(json) => tool_ok(json),
            Err(e) => tool_err(e),
        },
        Err(e) => core_err(&e),
    }
}

/// What `conductor_queue_status` was asked for: the options of `conductor queue status` (#4516).
#[derive(Debug, Clone, Default)]
struct StatusOptions {
    all: bool,
    /// Accepted for the CLI's `--open`; the tool leaves the finished items out anyway.
    open: bool,
    brief: bool,
    repos: Vec<String>,
    base: Option<String>,
}

/// Refresh readiness through `lookup` and return the status JSON `conductor queue status
/// --json` prints for the same `repo`, `base` and `brief`, without the finished items unless
/// `all`, plus `finished_hidden`, how many were left out.
fn queue_status(
    conductor: &Conductor,
    options: &StatusOptions,
    lookup: &dyn MergeLookup,
) -> CallToolResult {
    if options.all && (options.open || options.brief) {
        return tool_err(
            "`all` returns the finished items, which `open` and `brief` leave out: pass one of them",
        );
    }
    let filter = queue::StatusFilter {
        repos: options.repos.clone(),
        base: options.base.clone(),
        open: !options.all,
    };
    // An unknown repo fails before the queue is read.
    let filter = match filter.resolve(&conductor.conn, &conductor.config) {
        Ok(filter) => filter,
        Err(e) => return tool_err(e),
    };
    let read = queue::refresh_queue(&conductor.conn, &conductor.config, lookup)
        .and_then(|read| Ok((read.entries, read.runner?)));
    let (entries, runner) = match read {
        Ok(read) => read,
        Err(e) => return tool_err(e),
    };
    let now = chrono::Utc::now();
    let mode = match conductor.config.current_watch_mode(&conductor.conn, now) {
        Ok(mode) => mode,
        Err(e) => return tool_err(e),
    };
    let view = queue::StatusView {
        filter,
        brief: options.brief,
        count_hidden: true,
    };
    let json = match view.json_for_read(
        &conductor.conn,
        &conductor.config,
        entries,
        &runner,
        &mode,
        now,
    ) {
        Ok(json) => json,
        Err(e) => return tool_err(e),
    };
    match serde_json::to_string_pretty(&json) {
        Ok(json) => tool_ok(json),
        Err(e) => tool_err(e),
    }
}

/// Block until the queue needs a person, has an item over `cost_cap`, is held for the usage limit,
/// has nothing left to run or lost its runner, has a release ready to ship (#4748), or
/// `timeout_secs` passes, ending only on the events of `exit_on` when it is given (#4174), and not
/// for what the items of `ignore` need a person for now (#4302), nor for what the `cursor` given
/// as `since` reported while it stays the same (#4517; an empty one counts as none). Returns the JSON
/// `conductor queue wait --json` prints, plus a `note` when the timeout was capped.
pub(super) fn tool_queue_wait(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
    progress: Option<&dyn Fn(String)>,
) -> CallToolResult {
    use super::runs::{capped_note, effective_timeout, WAIT_DEFAULT_TIMEOUT_SECS};

    let repos = list_arg!(args, "repo");
    let requested = get_arg_usize(args, "timeout_secs").unwrap_or(WAIT_DEFAULT_TIMEOUT_SECS);
    let (timeout_secs, capped) = effective_timeout(requested, progress.is_some());
    let exit_on = list_arg!(args, "exit_on");
    let exit_on = if exit_on.is_empty() {
        queue::QueueWaitEvent::ALL.to_vec()
    } else {
        match queue::QueueWaitEvent::parse_list(&exit_on) {
            Ok(events) => events,
            Err(e) => return tool_err(e),
        }
    };
    let cost_cap = match cost_cap_arg(args) {
        Ok(cap) => cap,
        Err(e) => return tool_err(e),
    };
    let opts = queue::QueueWaitOptions {
        repos,
        timeout: Some(std::time::Duration::from_secs(timeout_secs as u64)),
        exit_on,
        ignore: list_arg!(args, "ignore"),
        since: get_arg(args, "since")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        cost_cap,
        // An MCP tool's caller is an agent (#4473).
        started_by: queue::Actor::Agent,
        ..Default::default()
    };
    let mut on_progress = |p: &queue::QueueWaitProgress| {
        if let Some(send) = progress {
            send(queue::format_queue_wait_progress(p));
        }
    };
    let summary =
        match queue::wait_for_queue(&conductor.conn, &conductor.config, &opts, &mut on_progress) {
            Ok(s) => s,
            Err(e) => return tool_err(e),
        };
    let mut json = queue::wait_json(&summary);
    if let Some(cap) = capped {
        json["note"] = capped_note(cap, progress.is_some(), "conductor_queue_wait").into();
    }
    match serde_json::to_string_pretty(&json) {
        Ok(json) => tool_ok(json),
        Err(e) => tool_err(e),
    }
}

/// The `cost_cap` of a queue wait (#3998): a number of US dollars, 0 or more, or a string of one.
fn cost_cap_arg(args: &serde_json::Map<String, Value>) -> Result<Option<f64>, String> {
    let value = match args.get("cost_cap") {
        None | Some(Value::Null) => return Ok(None),
        Some(value) => value,
    };
    let text = match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    conductor_core::queue::parse_cost_cap(&text)
        .map(Some)
        .map_err(|e| format!("cost_cap: {e}"))
}

/// Start the detached queue runner, or report the live one (and cancel its pending stop and
/// clear a usage hold).
pub(super) fn tool_queue_run(conductor: &Conductor) -> CallToolResult {
    use crate::queue_host::start_runner;

    let exe = match crate::background::launch::run_exe() {
        Ok(exe) => exe,
        Err(e) => return tool_err(format!("{e:#}")),
    };
    match start_runner(&conductor.conn, &conductor.config, &exe) {
        Ok(outcome) => match outcome.describe() {
            (message, false) => match crate::queue_host::paused_note(&conductor.conn) {
                Ok(Some(note)) => tool_ok(format!("{message}\n{note}")),
                _ => tool_ok(message),
            },
            (message, true) => tool_err(message),
        },
        Err(e) => tool_err(format!("{e:#}")),
    }
}

/// Ask the live queue runner to stop starting items and exit; started runs keep going.
pub(super) fn tool_queue_stop(conductor: &Conductor) -> CallToolResult {
    match runner::request_stop(&conductor.conn) {
        Ok(stopped) => tool_ok(crate::queue_host::stop_message(stopped)),
        Err(e) => tool_err(e),
    }
}

/// Pause the queue without stopping its runner (#4040). Same as `conductor queue pause`.
pub(super) fn tool_queue_pause(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let request = queue::PauseRequest {
        reason: get_arg(args, "reason").map(str::to_string),
        for_: get_arg(args, "for")
            .filter(|f| !f.trim().is_empty())
            .map(str::to_string),
        let_merges_finish: get_bool_arg(args, "let_merges_finish"),
        in_flight: get_bool_arg(args, "in_flight"),
        except: match get_list_arg(args, "except") {
            Ok(except) => except,
            Err(e) => return tool_err(e),
        },
    };
    let caller = Caller::agent(&conductor.config);
    match crate::queue_host::pause(&conductor.conn, &caller, &request) {
        Ok(message) => tool_ok(message),
        Err(e) => tool_err(format!("{e:#}")),
    }
}

/// End the queue pause. Same as `conductor queue resume`.
pub(super) fn tool_queue_resume(conductor: &Conductor) -> CallToolResult {
    let caller = Caller::agent(&conductor.config);
    match crate::queue_host::resume(&conductor.conn, &caller) {
        Ok(message) => tool_ok(message),
        Err(e) => tool_err(format!("{e:#}")),
    }
}

/// `value`, or why there is none, as the tool's reply.
fn json_reply(value: conductor_core::error::Result<impl serde::Serialize>) -> CallToolResult {
    match value.map(|v| serde_json::to_string_pretty(&v)) {
        Ok(Ok(json)) => tool_ok(json),
        Ok(Err(e)) => tool_err(e),
        Err(e) => tool_err(e),
    }
}

/// How long a milestone took and where the time went (#4250). Same JSON as `conductor queue
/// milestone-report --json`.
pub(super) fn tool_queue_milestone_report(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let milestone = require_arg!(args, "milestone");
    let repo = require_arg!(args, "repo");
    let now = chrono::Utc::now();
    match queue::milestone_report(&conductor.conn, &conductor.config, repo, milestone, now) {
        Ok(None) => tool_err(queue::nothing_to_report(repo, milestone)),
        report => json_reply(report),
    }
}

/// What happened since a time (#4004). Same JSON as `conductor queue recap --json`.
pub(super) fn tool_queue_recap(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    queue_recap_at(conductor, args, chrono::Utc::now())
}

/// [`tool_queue_recap`] made at `now`.
fn queue_recap_at(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
    now: chrono::DateTime<chrono::Utc>,
) -> CallToolResult {
    let since = match queue::parse_recap_since(get_arg(args, "since"), now) {
        Ok(since) => since,
        Err(e) => return tool_err(e),
    };
    let repo = get_arg(args, "repo");
    json_reply(queue::queue_recap(
        &conductor.conn,
        &conductor.config,
        since,
        repo,
        now,
    ))
}

/// The queue's pools and which workflows use them (#4038, #4086). Same JSON as `conductor queue pool list --json`.
pub(super) fn tool_queue_pool_list(conductor: &Conductor) -> CallToolResult {
    let now = chrono::Utc::now();
    json_reply(pools::pool_overview_json(
        &conductor.conn,
        &conductor.config.queue,
        now,
    ))
}

/// Set a pool's size live. Same as `conductor queue pool set`, with the stored usage reading for
/// the agents' pool: a tool doesn't probe.
pub(super) fn tool_queue_pool_set(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let pool = require_arg!(args, "pool");
    let capacity = match get_arg_usize(args, "capacity").and_then(|n| u32::try_from(n).ok()) {
        Some(capacity) => capacity,
        None => return tool_err("capacity must be a whole number, 0 or more"),
    };
    let for_ = get_arg(args, "for").filter(|f| !f.trim().is_empty());
    let set = pools::open_pools_of(&conductor.conn)
        .and_then(|ops| pools::set_pool_size(&ops, pool, capacity, for_, chrono::Utc::now()));
    let set = match set.map(serde_json::to_value) {
        Ok(Ok(set)) => set,
        Ok(Err(e)) => return tool_err(e),
        Err(e) => return tool_err(e),
    };
    json_reply(Ok(with_usage(conductor, pool, set)))
}

/// `set`, with `usage` when `pool` is the agents'. The size is set already, so a reading that
/// fails leaves it null.
fn with_usage(conductor: &Conductor, pool: &str, mut set: Value) -> Value {
    if pools::is_agent_pool(pool) {
        set["usage"] = super::runs::stored_usage(conductor)
            .ok()
            .and_then(|report| serde_json::to_value(report).ok())
            .unwrap_or_default();
    }
    set
}

/// Give a pool its size from the config back. Same as `conductor queue pool reset`.
pub(super) fn tool_queue_pool_reset(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let pool = require_arg!(args, "pool");
    json_reply(
        pools::open_pools_of(&conductor.conn)
            .and_then(|ops| pools::reset_pool_size(&ops, pool, chrono::Utc::now())),
    )
}

/// The `runs` argument, if one is given.
fn runs_arg(args: &serde_json::Map<String, Value>) -> Result<Option<RunsChoice>, String> {
    get_arg(args, "runs")
        .filter(|runs| !runs.trim().is_empty())
        .map(|runs| runs.trim().parse())
        .transpose()
}

/// Choose the pool of a workflow's runs. Same as `conductor queue pool assign`.
pub(super) fn tool_queue_pool_assign(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let workflow = require_arg!(args, "workflow");
    let pool = require_arg!(args, "pool");
    let runs = match runs_arg(args) {
        Ok(runs) => runs,
        Err(e) => return tool_err(e),
    };
    let capacity = match args.get("capacity").filter(|given| !given.is_null()) {
        None => None,
        Some(_) => match get_arg_usize(args, "capacity").and_then(|n| u32::try_from(n).ok()) {
            Some(capacity) => Some(capacity),
            None => return tool_err("capacity must be a whole number, 0 or more"),
        },
    };
    let given = |name: &str| {
        get_arg(args, name)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_string)
    };
    let request = AssignRequest {
        workflow: workflow.to_string(),
        pool: pool.to_string(),
        repo: given("repo"),
        runs,
        capacity,
        for_: given("for"),
    };
    json_reply(crate::queue_host::assign_pool(
        &conductor.conn,
        &conductor.config,
        &request,
    ))
}

/// Remove a live assignment. Same as `conductor queue pool unassign`.
pub(super) fn tool_queue_pool_unassign(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let workflow = require_arg!(args, "workflow");
    let runs = match runs_arg(args) {
        Ok(runs) => runs,
        Err(e) => return tool_err(e),
    };
    let repo = get_arg(args, "repo").filter(|repo| !repo.trim().is_empty());
    json_reply(crate::queue_host::unassign_pool(
        &conductor.conn,
        &conductor.config,
        workflow,
        repo,
        runs,
    ))
}

pub(super) fn tool_queue_add(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let lookup = GhMergeLookup::new();
    queue_add_listing(conductor, args, &AddIo::live(&lookup))
}

/// [`tool_queue_add`], with what the add asks of the outside given by the caller: the merge
/// lookup, the milestone listing, the ticket fetch (a ticket the database doesn't know syncs the
/// repo's tickets once with it) and origin's branches and releases.
fn queue_add_listing(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
    io: &AddIo<'_>,
) -> CallToolResult {
    let repo_slug = require_arg!(args, "repo");
    let milestone = conductor_core::github::normalize_milestone(get_arg(args, "milestone"));
    let tickets = list_arg!(args, "tickets");
    let source = match (milestone, tickets.is_empty()) {
        (Some(_), false) => return tool_err("Give either milestone or tickets, not both"),
        (None, true) => return tool_err("Give milestone or tickets"),
        (Some(title), true) => AddSource::Milestone(title),
        (None, false) => AddSource::Tickets(&tickets),
    };
    let request = AddRequest {
        repo: repo_slug,
        source,
        base: get_arg(args, "base").filter(|b| !b.trim().is_empty()),
        workflow: get_arg(args, "workflow").filter(|w| !w.trim().is_empty()),
        force: get_bool_arg(args, "force"),
        force_base: get_bool_arg(args, "force_base"),
        // On unless `check: false` (#3872).
        no_check: args.contains_key("check") && !get_bool_arg(args, "check"),
        before: get_arg(args, "before"),
        after: get_arg(args, "after"),
        first: get_bool_arg(args, "first"),
        last: get_bool_arg(args, "last"),
        after_release: get_arg(args, "after_release").filter(|v| !v.trim().is_empty()),
    };
    match queue::add_to_queue(&conductor.conn, &conductor.config, &request, io) {
        Ok(report) => match serde_json::to_string_pretty(&report) {
            Ok(json) => tool_ok(json),
            Err(e) => tool_err(e),
        },
        Err(e) => tool_err(e),
    }
}

pub(super) fn tool_queue_remove(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let tickets = list_arg!(args, "tickets");
    if tickets.is_empty() {
        return tool_err("Missing required argument: tickets");
    }
    match queue::remove_items(&conductor.conn, &tickets) {
        Ok(removed) => tool_ok(format!(
            "Removed from the queue: {}",
            removed
                .iter()
                .map(queue::QueueItem::label)
                .collect::<Vec<_>>()
                .join(", ")
        )),
        Err(e) => tool_err(e),
    }
}

/// Move one or several tickets, as a block, before or after another, first or last. Same path
/// as `conductor queue move`.
pub(super) fn tool_queue_move(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let tickets = list_arg!(args, "ticket");
    if tickets.is_empty() {
        return tool_err("Missing required argument: ticket");
    }
    match crate::queue_host::move_tickets(
        &conductor.conn,
        &tickets,
        get_arg(args, "before"),
        get_arg(args, "after"),
        get_bool_arg(args, "first"),
        get_bool_arg(args, "last"),
    ) {
        Ok(message) => tool_ok(message),
        Err(e) => tool_err(format!("{e:#}")),
    }
}

/// Remove every pending, ready, parked or failed item (optionally one repo's), or with
/// `dry_run` only list them. Returns the `ClearReport` JSON. Same as
/// `conductor queue clear --yes`.
pub(super) fn tool_queue_clear(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let repo = get_arg(args, "repo").filter(|r| !r.trim().is_empty());
    let dry_run = get_bool_arg(args, "dry_run");
    let report = match queue::clear(&conductor.conn, &conductor.config, repo, dry_run) {
        Ok(report) => report,
        Err(e) => return tool_err(e),
    };
    match serde_json::to_string_pretty(&report) {
        Ok(json) => tool_ok(json),
        Err(e) => tool_err(e),
    }
}

/// Sign off on an item that waits for it after a COMMENT review, so the runner merges it, or start
/// one its check or an unresolved blocker holds. Same path as
/// `conductor queue approve`.
pub(super) fn tool_queue_approve(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let ticket = require_arg!(args, "ticket");
    let caller = Caller::agent(&conductor.config);
    match crate::queue_host::approve(&conductor.conn, &conductor.config, ticket, caller) {
        Ok(message) => tool_ok(message),
        Err(e) => anyhow_err(&e),
    }
}

/// Check a ticket that hasn't started again. Same path as `conductor queue recheck`.
pub(super) fn tool_queue_recheck(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let ticket = require_arg!(args, "ticket");
    let caller = Caller::agent(&conductor.config);
    match crate::queue_host::recheck(&conductor.conn, &conductor.config, ticket, caller) {
        Ok(message) => tool_ok(message),
        Err(e) => anyhow_err(&e),
    }
}

/// Everything about one queue item (#4515), read only: the same JSON `conductor queue show
/// <ticket> --json` prints, through the same [`queue::show_json`].
pub(super) fn tool_queue_show(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let ticket = require_arg!(args, "ticket");
    let shown = match queue::show_item(
        &conductor.conn,
        &conductor.config,
        ticket,
        chrono::Utc::now(),
    ) {
        Ok(shown) => shown,
        Err(e) => return tool_err(e),
    };
    match serde_json::to_string_pretty(&queue::show_json(&shown)) {
        Ok(json) => tool_ok(json),
        Err(e) => tool_err(e),
    }
}

/// Answer a ticket its ready check held as not ready (#4519): post the text on its GitHub issue,
/// sync the issue and its blockers, and check it again. Same path as `conductor queue answer`.
pub(super) fn tool_queue_answer(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let visibility = conductor_core::private_names::GhVisibility::default_cache();
    answer_with(conductor, args, &queue::GhAnswerGithub, &visibility)
}

/// [`tool_queue_answer`] with GitHub and the repos' visibilities from `github` and `visibility`.
fn answer_with(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
    github: &dyn queue::AnswerGithub,
    visibility: &dyn conductor_core::private_names::VisibilitySource,
) -> CallToolResult {
    let ticket = require_arg!(args, "ticket");
    let body = require_arg!(args, "body");
    let caller = Caller::agent(&conductor.config);
    let (conn, config) = (&conductor.conn, &conductor.config);
    match crate::queue_host::answer(conn, config, ticket, body, caller, github, visibility) {
        Ok(message) => tool_ok(message),
        Err(e) => anyhow_err(&e),
    }
}

/// The device suites on a base branch (#4491): show their state, run them again (`action` run)
/// or lift the hold (`action` accept, which an agent is refused). Same path as `conductor queue
/// branch-suites`.
pub(super) fn tool_queue_branch_suites(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let repo = require_arg!(args, "repo");
    let base = require_arg!(args, "base");
    let (run, accept) = match get_arg(args, "action").map(str::trim).unwrap_or("show") {
        "" | "show" => (false, false),
        "run" => (true, false),
        "accept" => (false, true),
        other => return tool_err(format!("unknown action '{other}': use show, run or accept")),
    };
    let caller = Caller::agent(&conductor.config);
    let (conn, config) = (&conductor.conn, &conductor.config);
    let message =
        match crate::queue_host::branch_suites(conn, config, repo, base, run, accept, &caller) {
            Ok(message) => message,
            Err(e) => return anyhow_err(&e),
        };
    let status = queue::find_repo(conn, config, repo)
        .and_then(|repo| queue::branch_suites::show(conn, &repo, base));
    let mut json = match status.map(serde_json::to_value) {
        Ok(Ok(json)) => json,
        Ok(Err(e)) => return tool_err(e),
        Err(e) => return tool_err(e),
    };
    if let Some(message) = message {
        json["message"] = message.into();
    }
    match serde_json::to_string_pretty(&json) {
        Ok(json) => tool_ok(json),
        Err(e) => tool_err(e),
    }
}

/// Re-queue a failed item, optionally resuming its run from a step, or close an item its run
/// found already fixed (`action` `close_as_fixed`). Same path as `conductor queue retry`.
pub(super) fn tool_queue_retry(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let ticket = require_arg!(args, "ticket");
    let from_step = get_arg(args, "from_step")
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);
    let action = match get_arg(args, "action").filter(|s| !s.trim().is_empty()) {
        None => None,
        Some(a) => match serde_json::from_value::<RetryAction>(Value::String(a.trim().into())) {
            Ok(action) => Some(action),
            Err(_) => {
                return tool_err(format!(
                    "unknown action '{a}': use close_as_fixed, start_over, resume, merge_again, \
                     fix_from_note, check_again or use_finished_run"
                ))
            }
        },
    };
    let request = match RetryRequest::new(action, from_step) {
        Ok(request) => request,
        Err(e) => return tool_err(e),
    };
    let after = get_arg(args, "after")
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let max_turns = match max_turns_arg(args) {
        Ok(max_turns) => max_turns,
        Err(e) => return tool_err(e),
    };
    let caller = Caller::agent(&conductor.config);
    match crate::queue_host::retry(&conductor.conn, ticket, &request, after, max_turns, caller) {
        Ok(message) => tool_ok(message),
        Err(e) => anyhow_err(&e),
    }
}

/// The `max_turns` argument (#4089): a whole number of 1 or more, or none. The reading and its
/// refusals are core's, shared with the API.
pub(super) fn max_turns_arg(
    args: &serde_json::Map<String, Value>,
) -> std::result::Result<Option<u32>, String> {
    conductor_core::workflow::turn_limit::parse_max_turns(args.get("max_turns"))
}

/// Mark a failed item as being fixed, or with `clear` remove the mark. Same path as
/// `conductor queue fixing`.
pub(super) fn tool_queue_fixing(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let ticket = require_arg!(args, "ticket");
    let clear = get_bool_arg(args, "clear");
    let note = get_arg(args, "note");
    let hours = match args.get("hours").filter(|v| !v.is_null()) {
        None => None,
        Some(_) => match get_arg_usize(args, "hours").and_then(|h| u32::try_from(h).ok()) {
            Some(h) => Some(h),
            None => return tool_err("hours must be a whole number from 1 to 24"),
        },
    };
    match (clear, note.is_some(), hours.is_some()) {
        (true, true, _) | (true, _, true) => {
            return tool_err("clear removes the mark: don't pass note or hours with it")
        }
        (false, false, _) => return tool_err("Missing required argument: note (or pass clear)"),
        _ => {}
    }
    let caller = Caller::agent(&conductor.config);
    match crate::queue_host::fixing(&conductor.conn, ticket, note, hours, clear, caller) {
        Ok(message) => tool_ok(message),
        Err(e) => anyhow_err(&e),
    }
}

/// Hold an item's merge until another queued ticket merges, or with `clear` end the hold. Same
/// path as `conductor queue hold`.
pub(super) fn tool_queue_hold(
    conductor: &Conductor,
    args: &serde_json::Map<String, Value>,
) -> CallToolResult {
    let ticket = require_arg!(args, "ticket");
    let clear = get_bool_arg(args, "clear");
    let after = get_arg(args, "after")
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match (clear, after.is_some()) {
        (true, true) => return tool_err("clear ends the hold: don't pass after with it"),
        (false, false) => return tool_err("Missing required argument: after (or pass clear)"),
        _ => {}
    }
    match crate::queue_host::hold(&conductor.conn, ticket, after, clear) {
        Ok(message) => tool_ok(message),
        Err(e) => tool_err(format!("{e:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::tools::test_helpers::{err_text, make_test_conductor};
    use crate::test_support::{queued, NothingMerged};
    use conductor_core::error::Result;
    use conductor_core::repo::Repo;
    use conductor_core::test_helpers::{insert_test_repo, make_ticket, StubTicketFetch, TestDb};
    use conductor_core::tickets::{TicketInput, TicketSyncer};
    use serde_json::json;

    /// A fetch that knows no tickets and never runs `gh`.
    fn no_fetch() -> StubTicketFetch {
        StubTicketFetch::default()
    }

    /// [`tool_queue_add`] with `lookup` and without `gh`: a sync finds no tickets.
    fn queue_add(
        conductor: &Conductor,
        args: &serde_json::Map<String, Value>,
        lookup: &dyn MergeLookup,
    ) -> CallToolResult {
        queue_add_with(conductor, args, lookup, &no_fetch())
    }

    /// [`tool_queue_add`] with `lookup` and `fetch`.
    fn queue_add_with(
        conductor: &Conductor,
        args: &serde_json::Map<String, Value>,
        lookup: &dyn MergeLookup,
        fetch: &StubTicketFetch,
    ) -> CallToolResult {
        let io = AddIo {
            lookup,
            list_milestone: &queue::list_milestone_tickets,
            fetch,
            // Origin has every branch and release asked about.
            branch_exists: &|_, _| Ok(true),
            release_known: &|_, _| Ok(true),
        };
        queue_add_listing(conductor, args, &io)
    }

    fn args(v: Value) -> serde_json::Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    fn text(r: &CallToolResult) -> String {
        assert_ne!(r.is_error, Some(true), "{:?}", r.content);
        r.content[0].as_text().unwrap().text.clone()
    }

    fn status_json(c: &Conductor, all: bool) -> Value {
        let options = StatusOptions {
            all,
            ..Default::default()
        };
        status_json_for(c, &options)
    }

    /// The tool's JSON for `options`.
    fn status_json_for(c: &Conductor, options: &StatusOptions) -> Value {
        serde_json::from_str(&text(&queue_status(c, options, &NothingMerged))).unwrap()
    }

    /// The repo `alpha` (`r1`) with tickets 1 and 2, in the watch mode `night` and with night's
    /// values as its `[queue.agent]` (#3999), so that the tools may do what night allows.
    fn seeded() -> (TestDb, Conductor) {
        let (file, c) = make_test_conductor();
        insert_test_repo(&c.conn, "r1", "alpha", "/tmp/mcp-queue-alpha");
        let checkout = file.path().parent().unwrap().to_path_buf();
        conductor_core::test_helpers::let_agents_act(&c.conn, "r1", &checkout);
        TicketSyncer::new(&c.conn)
            .upsert_tickets("r1", &[make_ticket("1", "one"), make_ticket("2", "two")])
            .unwrap();
        (file, c)
    }

    #[test]
    fn the_report_is_cores_and_a_milestone_with_nothing_is_an_error() {
        let (_f, c) = seeded();
        let queued = "2026-01-10T10:00:00Z".parse().unwrap();
        queue::insert_merged_ticket(&c.conn, "r1", "7", "release/1.2.0", queued);
        let report = |milestone: &str, repo: &str| {
            tool_queue_milestone_report(&c, &args(json!({"milestone": milestone, "repo": repo})))
        };

        let shown: Value = serde_json::from_str(&text(&report("1.2.0", "alpha"))).unwrap();
        // It is merged, so the time of the call changes nothing: the tool reads the real clock,
        // and core's report at a fixed time a day after it was queued is the same.
        let now = queued + chrono::Duration::days(1);
        let core = queue::milestone_report(&c.conn, &c.config, "alpha", "1.2.0", now).unwrap();
        assert_eq!(shown, serde_json::to_value(core.unwrap()).unwrap());
        assert_eq!(shown["wall_ms"], 50 * 60_000);

        let nothing = err_text(&report("9.9.9", "alpha"));
        assert!(nothing.contains("release/9.9.9 in alpha"), "{nothing}");
        assert!(err_text(&report("1.2.0", "nope")).contains("nope"));
    }

    #[test]
    fn a_pause_shows_in_the_status_and_resume_clears_it() {
        let (_f, c) = seeded();
        assert_eq!(status_json(&c, false)["runner"]["pause"], Value::Null);
        assert_eq!(status_json(&c, false)["in_flight"], false);

        let paused = tool_queue_pause(
            &c,
            &args(json!({"reason": "cutting 0.34.2", "for": "2h", "let_merges_finish": true})),
        );
        assert!(text(&paused).starts_with("Queue paused since "));
        let pause = &status_json(&c, false)["runner"]["pause"];
        assert_eq!(pause["reason"], "cutting 0.34.2");
        assert_eq!(pause["let_merges_finish"], true);
        assert!(pause["since"].is_string());
        assert!(pause["until"].is_string());

        assert!(text(&tool_queue_resume(&c)).starts_with("Queue resumed"));
        assert_eq!(status_json(&c, false)["runner"]["pause"], Value::Null);
        assert_eq!(text(&tool_queue_resume(&c)), "The queue wasn't paused.");
    }

    /// The kind, actor, note and whether there is a detail, of each pause and resume recorded.
    fn pause_rows(c: &Conductor) -> Vec<(String, String, Option<String>, bool)> {
        let now = chrono::Utc::now();
        let day = chrono::Duration::days(1);
        queue::actions_between(&c.conn, now - day, now + day, None)
            .unwrap()
            .into_iter()
            .filter(|r| matches!(r.kind.name().as_str(), "pause" | "resume"))
            .map(|r| (r.kind.name(), r.actor.name(), r.note, r.detail.is_some()))
            .collect()
    }

    /// A pause and a resume from MCP each add one row, an agent's, with the reason (#4700); a
    /// refused pause and a resume of a queue that isn't paused add none.
    #[test]
    fn a_pause_and_a_resume_from_mcp_each_add_one_row() {
        let (_f, c) = seeded();
        let refused = tool_queue_pause(&c, &args(json!({"for": "soon"})));
        assert!(err_text(&refused).contains("pause length"));
        assert!(pause_rows(&c).is_empty(), "a refused pause adds no row");

        text(&tool_queue_pause(
            &c,
            &args(json!({"reason": "cutting 0.34.2", "for": "2h"})),
        ));
        let paused = (
            "pause".to_string(),
            "agent".to_string(),
            Some("cutting 0.34.2".to_string()),
            true,
        );
        assert_eq!(pause_rows(&c), std::slice::from_ref(&paused));

        text(&tool_queue_resume(&c));
        let resumed = ("resume".to_string(), "agent".to_string(), None, false);
        assert_eq!(pause_rows(&c), [paused.clone(), resumed.clone()]);
        assert_eq!(text(&tool_queue_resume(&c)), "The queue wasn't paused.");
        assert_eq!(pause_rows(&c), [paused, resumed], "nothing to resume");
    }

    /// [`seeded`], with the pools of the contract fixture. The pool tools read the real clock,
    /// so the fixture is seeded at it, read once: its leases last hours past it.
    fn with_pools() -> (TestDb, Conductor) {
        use conductor_core::test_helpers::queue_fixture as fx;
        let (file, c) = make_test_conductor();
        let now = chrono::Utc::now();
        let fixture = fx::seed_at(&c.conn, now);
        fx::pools_at(&c.conn, &fixture, now);
        (file, c)
    }

    #[test]
    fn a_live_size_shows_in_the_status_until_it_is_reset() {
        let (_f, c) = with_pools();
        let json = |r: &CallToolResult| serde_json::from_str::<Value>(&text(r)).unwrap();
        let live = || status_json(&c, false)["runner"]["pools_set_live"].clone();

        let set = tool_queue_pool_set(&c, &args(json!({"pool": "agent", "capacity": 3})));
        let set = json(&set);
        assert_eq!(set["pools"][0]["capacity"], 3);
        assert!(set["usage"].get("estimate").is_some(), "{set}");
        assert_eq!(
            live(),
            json!([{"pool": "agent", "capacity": 3, "default_capacity": 2, "until": null}])
        );
        let list = json(&tool_queue_pool_list(&c));
        assert_eq!(list["pools"][0], set["pools"][0]);

        let reset = json(&tool_queue_pool_reset(&c, &args(json!({"pool": "agent"}))));
        assert_eq!(reset["had_override"], true);
        assert_eq!(live(), json!([]));

        let set = tool_queue_pool_set(&c, &args(json!({"pool": "check", "capacity": 2})));
        assert!(json(&set).get("usage").is_none());
    }

    /// `conductor_queue_pool_list` gives a command's `command` (#4808) as conductor-core's list
    /// does, which `queue pool list --json` prints.
    #[test]
    fn the_pool_list_gives_a_commands_command_as_the_core_list_does() {
        use conductor_core::queue::pool_run::{check_pool_name, Caller, PoolLine, Turn};

        let (_f, c) = with_pools();
        let caller = Caller {
            run_id: None,
            step: None,
            under: Vec::new(),
            pid: 4242,
            label: Some("Test the parser".to_string()),
            worktree: None,
        };
        let command = ["/x/ui-test.sh", "--token", "s3cret"].map(str::to_string);
        let pool = check_pool_name("simulator").unwrap();
        let mut line = PoolLine::new(&c.conn, &c.config, pool, &caller, &command).unwrap();
        assert_eq!(line.try_start(chrono::Utc::now()).unwrap(), Turn::HasPlace);
        let id = line.holder_env();
        let holder_of = |list: &Value| -> Value {
            let pools = list["pools"].as_array().unwrap().iter();
            let mut holders = pools.flat_map(|pool| pool["holders"].as_array().unwrap());
            let found = holders.find(|h| h["holder"]["id"] == id.as_str());
            found
                .cloned()
                .unwrap_or_else(|| panic!("no holder {id}: {list}"))
        };

        let tool: Value = serde_json::from_str(&text(&tool_queue_pool_list(&c))).unwrap();
        let core = pools::pool_overview_json(&c.conn, &c.config.queue, chrono::Utc::now());
        let (tool, core) = (holder_of(&tool), holder_of(&core.unwrap()));
        assert_eq!(
            tool["command"],
            json!({
                "program": "ui-test.sh",
                "purpose": "Test the parser",
                "run_id": null,
                "step": null,
            })
        );
        assert_eq!(tool["command"], core["command"]);
        // Other holders have none.
        let list: Value = serde_json::from_str(&text(&tool_queue_pool_list(&c))).unwrap();
        let agent = &list["pools"].as_array().unwrap()[0];
        assert_eq!(agent["holders"][0]["holder"]["kind"], "run", "{agent}");
        assert!(agent["holders"][0].get("command").is_none(), "{agent}");
    }

    #[test]
    fn a_bad_pool_size_is_refused() {
        let (_f, c) = with_pools();
        for (bad, says) in [
            (json!({"pool": "agent"}), "whole number"),
            (json!({"pool": "agent", "capacity": -1}), "whole number"),
            (
                json!({"pool": "agent", "capacity": 2, "for": "soon"}),
                "how long the size lasts",
            ),
        ] {
            let refused = tool_queue_pool_set(&c, &args(bad));
            assert!(err_text(&refused).contains(says), "{refused:?}");
        }
    }

    #[test]
    fn a_bad_pause_length_is_refused() {
        let (_f, c) = seeded();
        let refused = tool_queue_pause(&c, &args(json!({"for": "soon"})));
        assert!(err_text(&refused).contains("pause length"));
        assert_eq!(status_json(&c, false)["runner"]["pause"], Value::Null);
    }

    #[test]
    fn a_named_umbrella_is_refused_unless_forced() {
        let (_f, c) = seeded();
        let mut part = make_ticket("3", "three");
        part.body = "Part 1/1 of #1".to_string();
        TicketSyncer::new(&c.conn)
            .upsert_tickets("r1", &[part])
            .unwrap();
        let refused = queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": ["1"]})),
            &NothingMerged,
        );
        assert!(err_text(&refused).contains("umbrella of #3"));
        let forced = queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": ["1"], "force": true})),
            &NothingMerged,
        );
        assert!(text(&forced).contains("alpha"));
    }

    /// [`seeded`], with alpha's checkout a clone of a bare origin that has `main` and
    /// `extra` branches. Returns the temp dir that holds both.
    fn seeded_with_origin(extra: &[&str]) -> (TestDb, Conductor, tempfile::TempDir) {
        use conductor_core::test_helpers::{bare_remote_with_commit, git_fixture};
        let (f, c) = seeded();
        let dir = tempfile::tempdir().unwrap();
        let bare = bare_remote_with_commit(dir.path(), "origin");
        git_fixture(dir.path(), &["clone", "-q", &bare, "checkout"]);
        let checkout = dir.path().join("checkout");
        for b in extra {
            git_fixture(
                &checkout,
                &["push", "-q", "origin", &format!("HEAD:refs/heads/{b}")],
            );
        }
        c.conn
            .execute(
                "UPDATE repos SET local_path = ?1 WHERE id = 'r1'",
                [checkout.to_str().unwrap()],
            )
            .unwrap();
        (f, c, dir)
    }

    #[test]
    fn a_milestone_add_without_a_release_branch_is_refused() {
        let (_f, c, _dir) = seeded_with_origin(&[]);
        let refused = queue_add(
            &c,
            &args(json!({"repo": "alpha", "milestone": "9.9.9"})),
            &NothingMerged,
        );
        let msg = err_text(&refused);
        assert!(
            msg.contains("refs/heads/release/9.9.9") && msg.contains("git push origin"),
            "{msg}"
        );
        assert!(queue::list_items(&c.conn).unwrap().is_empty());
    }

    #[test]
    fn a_milestone_add_on_the_default_branch_is_refused_while_the_release_branch_exists() {
        let (_f, c, _dir) = seeded_with_origin(&["release/9.9.9"]);
        let base = queue::find_repo(&c.conn, &c.config, "alpha")
            .unwrap()
            .default_branch;
        let refused = queue_add(
            &c,
            &args(json!({"repo": "alpha", "milestone": "9.9.9", "base": base})),
            &NothingMerged,
        );
        let msg = err_text(&refused);
        assert!(
            msg.contains("release/9.9.9") && msg.contains("force_base"),
            "{msg}"
        );
        assert!(queue::list_items(&c.conn).unwrap().is_empty());
    }

    /// A milestone add of one open ticket, without `gh`.
    fn add_milestone(c: &Conductor, v: Value) -> Value {
        let list = |_: &Repo, title: &str| -> Result<Vec<TicketInput>> {
            assert_eq!(title, "9.9.9");
            Ok(vec![make_ticket("1", "one")])
        };
        let fetch = no_fetch();
        let io = AddIo {
            lookup: &NothingMerged,
            list_milestone: &list,
            fetch: &fetch,
            branch_exists: &|_, _| Ok(true),
            release_known: &|_, _| Ok(true),
        };
        let added = queue_add_listing(c, &args(v), &io);
        serde_json::from_str(&text(&added)).unwrap()
    }

    #[test]
    fn a_milestone_add_without_a_base_targets_the_release_branch() {
        let (_f, c, _dir) = seeded_with_origin(&["release/9.9.9"]);
        let report = add_milestone(
            &c,
            json!({"repo": "alpha", "milestone": "9.9.9", "check": false}),
        );
        assert_eq!(report["base_branch"], "release/9.9.9");
        assert_eq!(report["base_note"], queue::RELEASE_BRANCH_NOTE);
        assert_eq!(report["added"][0]["base_branch"], "release/9.9.9");
        assert_eq!(
            queue::list_items(&c.conn).unwrap()[0].base_branch,
            "release/9.9.9"
        );
    }

    #[test]
    fn a_forced_milestone_add_targets_the_default_branch() {
        let (_f, c, _dir) = seeded_with_origin(&["release/9.9.9"]);
        let base = queue::find_repo(&c.conn, &c.config, "alpha")
            .unwrap()
            .default_branch;
        let report = add_milestone(
            &c,
            json!({"repo": "alpha", "milestone": "9.9.9", "base": base, "force_base": true,
                   "check": false}),
        );
        assert_eq!(report["added"][0]["base_branch"], base.as_str());
        assert_eq!(queue::list_items(&c.conn).unwrap()[0].base_branch, base);
    }

    #[test]
    fn a_milestone_added_after_a_release_waits_for_it() {
        let (_f, c, _dir) = seeded_with_origin(&[]);
        let report = add_milestone(
            &c,
            json!({"repo": "alpha", "milestone": "9.9.9", "after_release": "9.9.8",
                   "check": false}),
        );
        assert_eq!(report["base_branch"], "release/9.9.9");
        assert_eq!(report["after_release"], "9.9.8");
        let items = queue::list_items(&c.conn).unwrap();
        assert_eq!(items[0].base_branch, "release/9.9.9");
        assert_eq!(items[0].after_release.as_ref().unwrap().version, "9.9.8");
    }

    #[test]
    fn a_release_whose_own_items_are_queued_is_taken_by_after_release() {
        let (_f, c) = seeded();
        TicketSyncer::new(&c.conn)
            .upsert_tickets("r1", &[make_ticket("3", "three")])
            .unwrap();
        // Origin knows only 9.9.7; 9.9.8's branch is cut once it ships (#4742).
        let list = |_: &Repo, title: &str| -> Result<Vec<TicketInput>> {
            assert_eq!(title, "9.9.9");
            Ok(vec![make_ticket("3", "three")])
        };
        let fetch = no_fetch();
        let io = AddIo {
            lookup: &NothingMerged,
            list_milestone: &list,
            fetch: &fetch,
            branch_exists: &|_, _| Ok(false),
            release_known: &|_, v| Ok(v == "9.9.7"),
        };
        let add = |v: Value| -> Value {
            serde_json::from_str(&text(&queue_add_listing(&c, &args(v), &io))).unwrap()
        };
        add(
            json!({"repo": "alpha", "tickets": ["1"], "base": "release/9.9.8",
                   "after_release": "9.9.7", "check": false}),
        );

        // Named tickets with a base.
        let report = add(
            json!({"repo": "alpha", "tickets": ["2"], "base": "release/9.9.9",
                                "after_release": "9.9.8", "check": false}),
        );
        assert_eq!(report["base_branch"], "release/9.9.9");
        assert_eq!(report["after_release"], "9.9.8");
        // A milestone.
        let report = add(json!({"repo": "alpha", "milestone": "9.9.9",
                                "after_release": "9.9.8", "check": false}));
        assert_eq!(report["base_branch"], "release/9.9.9");
        assert_eq!(report["after_release"], "9.9.8");
        assert_eq!(report["added"][0]["base_branch"], "release/9.9.9");

        let items = queue::list_items(&c.conn).unwrap();
        let waits: Vec<(String, String, String)> = items
            .iter()
            .map(|i| {
                let wait = i.after_release.as_ref().unwrap();
                (i.label(), i.base_branch.clone(), wait.version.clone())
            })
            .collect();
        let expected = [
            ("alpha#1", "release/9.9.8", "9.9.7"),
            ("alpha#2", "release/9.9.9", "9.9.8"),
            ("alpha#3", "release/9.9.9", "9.9.8"),
        ]
        .map(|(l, b, v)| (l.to_string(), b.to_string(), v.to_string()));
        assert_eq!(waits, expected);
    }

    /// Queue `repo`'s ticket `n` on `base`, at the end.
    fn queue_on(c: &Conductor, repo: &str, n: &str, base: &str) {
        let added = queue_add_with(
            c,
            &args(json!({"repo": repo, "tickets": [n], "base": base, "check": false})),
            &NothingMerged,
            &no_fetch(),
        );
        assert_ne!(added.is_error, Some(true), "{}", text(&added));
    }

    /// Add alpha#1 on release/9.9.9, waiting for 9.9.8, placed with `place` (`before` or
    /// `after`) `anchor`.
    fn add_placed_after_release(c: &Conductor, place: &str, anchor: &str) -> CallToolResult {
        let mut v = json!({"repo": "alpha", "tickets": ["1"], "base": "release/9.9.9",
                           "after_release": "9.9.8", "check": false});
        v[place] = json!(anchor);
        queue_add_with(c, &args(v), &NothingMerged, &no_fetch())
    }

    /// The release the queue item `spec` waits for.
    fn waits_for(c: &Conductor, spec: &str) -> Option<String> {
        queue::resolve_item(&c.conn, spec)
            .unwrap()
            .after_release
            .map(|w| w.version)
    }

    #[test]
    fn after_release_together_with_after_places_the_item_after_the_anchor() {
        let (_f, c) = seeded();
        queue_on(&c, "alpha", "2", "release/9.9.9");
        let added = add_placed_after_release(&c, "after", "alpha#2");
        let report: Value = serde_json::from_str(&text(&added)).unwrap();
        assert_eq!(
            report["placed"],
            json!({"placement": "after", "anchor": "alpha#2"})
        );
        assert_eq!(report["after_release"], "9.9.8");
        assert_eq!(queued(&c.conn), ["alpha#2", "alpha#1"]);
        assert_eq!(waits_for(&c, "alpha#1").as_deref(), Some("9.9.8"));
    }

    #[test]
    fn after_release_together_with_before_places_the_item_before_the_anchor() {
        let (_f, c) = seeded();
        queue_on(&c, "alpha", "2", "release/9.9.9");
        let added = add_placed_after_release(&c, "before", "alpha#2");
        let report: Value = serde_json::from_str(&text(&added)).unwrap();
        assert_eq!(
            report["placed"],
            json!({"placement": "before", "anchor": "alpha#2"})
        );
        assert_eq!(report["after_release"], "9.9.8");
        assert_eq!(queued(&c.conn), ["alpha#1", "alpha#2"]);
        assert_eq!(waits_for(&c, "alpha#1").as_deref(), Some("9.9.8"));
    }

    #[test]
    fn after_release_with_an_anchor_of_another_base_or_repo_is_refused() {
        let (_f, c) = seeded();
        queue_on(&c, "alpha", "2", "main");
        insert_test_repo(&c.conn, "r2", "beta", "/tmp/mcp-queue-beta");
        TicketSyncer::new(&c.conn)
            .upsert_tickets("r2", &[make_ticket("5", "five")])
            .unwrap();
        queue_on(&c, "beta", "5", "release/9.9.9");
        let other_base = add_placed_after_release(&c, "after", "alpha#2");
        assert_eq!(other_base.is_error, Some(true));
        let msg = err_text(&other_base);
        assert!(
            msg.contains("queued on main") && msg.contains("nothing was added"),
            "{msg}"
        );
        let other_repo = add_placed_after_release(&c, "before", "beta#5");
        assert_eq!(other_repo.is_error, Some(true));
        let msg = err_text(&other_repo);
        assert!(
            msg.contains("is a ticket of beta") && msg.contains("nothing was added"),
            "{msg}"
        );
        let mut left = queued(&c.conn);
        left.sort();
        assert_eq!(left, ["alpha#2", "beta#5"]);
    }

    #[test]
    fn an_unknown_ticket_is_synced_and_queued_in_one_call() {
        let (_f, c) = seeded();
        let fetch = StubTicketFetch::default().with_tickets("test/repo", &["1", "2", "7"]);
        let added = queue_add_with(
            &c,
            &args(json!({"repo": "alpha", "tickets": ["7"], "check": false})),
            &NothingMerged,
            &fetch,
        );
        let report: Value = serde_json::from_str(&text(&added)).unwrap();
        assert_eq!(report["added"].as_array().unwrap().len(), 1, "{report}");
        assert_eq!(fetch.fetches(), 1);
        assert_eq!(queued(&c.conn), ["alpha#7"]);
    }

    #[test]
    fn two_unknown_tickets_of_one_repo_cause_one_sync() {
        let (_f, c) = seeded();
        let fetch = StubTicketFetch::default().with_tickets("test/repo", &["1", "2", "7", "8"]);
        let added = queue_add_with(
            &c,
            &args(json!({"repo": "alpha", "tickets": ["7", "8"], "check": false})),
            &NothingMerged,
            &fetch,
        );
        let report: Value = serde_json::from_str(&text(&added)).unwrap();
        assert_eq!(report["added"].as_array().unwrap().len(), 2, "{report}");
        assert_eq!(fetch.fetches(), 1);
        assert_eq!(queued(&c.conn), ["alpha#7", "alpha#8"]);
    }

    #[test]
    fn a_known_ticket_causes_no_sync() {
        let (_f, c) = seeded();
        let fetch = StubTicketFetch::default().with_tickets("test/repo", &["1", "2"]);
        let added = queue_add_with(
            &c,
            &args(json!({"repo": "alpha", "tickets": ["1"], "check": false})),
            &NothingMerged,
            &fetch,
        );
        assert!(text(&added).contains("alpha"));
        assert_eq!(fetch.fetches(), 0);
        assert_eq!(queued(&c.conn), ["alpha#1"]);
    }

    #[test]
    fn a_ticket_that_does_not_exist_is_refused_after_a_sync_and_nothing_is_queued() {
        let (_f, c) = seeded();
        let fetch = StubTicketFetch::default().with_tickets("test/repo", &["1", "2"]);
        let refused = queue_add_with(
            &c,
            &args(json!({"repo": "alpha", "tickets": ["1", "99"], "check": false})),
            &NothingMerged,
            &fetch,
        );
        let message = err_text(&refused);
        let expected = queue::not_found_after_sync("alpha", "99", None).to_string();
        assert!(message.contains(&expected), "{message}");
        assert!(message.contains("synced just now"), "{message}");
        assert_eq!(fetch.fetches(), 1);
        assert!(queued(&c.conn).is_empty());
    }

    #[test]
    fn add_validates_its_arguments() {
        let (_f, c) = seeded();
        let missing = queue_add(&c, &args(json!({"tickets": ["1"]})), &NothingMerged);
        assert!(err_text(&missing).contains("repo"));
        let both = queue_add(
            &c,
            &args(json!({"repo": "alpha", "milestone": "0.1", "tickets": ["1"]})),
            &NothingMerged,
        );
        assert!(err_text(&both).contains("not both"));
        let neither = queue_add(&c, &args(json!({"repo": "alpha"})), &NothingMerged);
        assert!(err_text(&neither).contains("milestone or tickets"));
        let unknown = queue_add(
            &c,
            &args(json!({"repo": "nope", "tickets": ["1"]})),
            &NothingMerged,
        );
        assert_eq!(unknown.is_error, Some(true));
    }

    /// Tickets 1 to 5 in alpha, with 1, 2 and 3 queued in that order.
    fn queued_three() -> (TestDb, Conductor) {
        let (f, c) = seeded();
        TicketSyncer::new(&c.conn)
            .upsert_tickets(
                "r1",
                &[
                    make_ticket("3", "three"),
                    make_ticket("4", "four"),
                    make_ticket("5", "five"),
                ],
            )
            .unwrap();
        text(&queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": "1,2,3", "check": false})),
            &NothingMerged,
        ));
        (f, c)
    }

    #[test]
    fn a_placed_add_puts_the_block_after_the_anchor() {
        let (_f, c) = queued_three();
        let added = queue_add(
            &c,
            &args(json!({
                "repo": "alpha", "tickets": ["5", "4"], "after": "alpha#1", "check": false
            })),
            &NothingMerged,
        );
        let report: Value = serde_json::from_str(&text(&added)).unwrap();
        assert_eq!(
            report["placed"],
            json!({"placement": "after", "anchor": "alpha#1"})
        );
        assert_eq!(
            queued(&c.conn),
            ["alpha#1", "alpha#5", "alpha#4", "alpha#2", "alpha#3"]
        );
    }

    #[test]
    fn a_placed_add_with_both_or_an_unknown_anchor_adds_nothing() {
        let (_f, c) = queued_three();
        let both = queue_add(
            &c,
            &args(json!({
                "repo": "alpha", "tickets": ["4"], "before": "1", "after": "2"
            })),
            &NothingMerged,
        );
        assert!(err_text(&both).contains("not both"));
        let unknown = queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": ["4"], "after": "alpha#99"})),
            &NothingMerged,
        );
        assert!(err_text(&unknown).contains("no queue item matches"));
        assert_eq!(queued(&c.conn), ["alpha#1", "alpha#2", "alpha#3"]);
    }

    #[test]
    fn move_places_one_or_several_tickets_as_a_block() {
        let (_f, c) = queued_three();
        let moved = tool_queue_move(&c, &args(json!({"ticket": "alpha#3", "before": "alpha#1"})));
        assert_eq!(text(&moved), "Moved alpha#3 before alpha#1");
        assert_eq!(queued(&c.conn), ["alpha#3", "alpha#1", "alpha#2"]);
        let moved = tool_queue_move(
            &c,
            &args(json!({"ticket": ["alpha#1", "alpha#3"], "after": "alpha#2"})),
        );
        assert_eq!(text(&moved), "Moved alpha#1, alpha#3 after alpha#2");
        assert_eq!(queued(&c.conn), ["alpha#2", "alpha#1", "alpha#3"]);
    }

    #[test]
    fn move_refuses_itself_an_unqueued_ticket_and_a_bad_placement() {
        let (_f, c) = queued_three();
        let cases = [
            (
                json!({"ticket": "alpha#1", "after": "alpha#1"}),
                "relative to itself",
            ),
            (
                json!({"ticket": ["alpha#1", "alpha#2"], "before": "2"}),
                "relative to itself",
            ),
            (
                json!({"ticket": "alpha#4", "after": "alpha#1"}),
                "no queue item matches",
            ),
            (
                json!({"ticket": "alpha#1", "after": "alpha#4"}),
                "no queue item matches",
            ),
            (
                json!({"ticket": "alpha#1", "before": "2", "after": "3"}),
                "not both",
            ),
            (json!({"ticket": "alpha#1"}), "exactly one"),
            (json!({"after": "alpha#1"}), "ticket"),
        ];
        for (a, want) in cases {
            let r = tool_queue_move(&c, &args(a.clone()));
            assert!(err_text(&r).contains(want), "{a}: {}", err_text(&r));
        }
        assert_eq!(queued(&c.conn), ["alpha#1", "alpha#2", "alpha#3"]);
    }

    #[test]
    fn move_first_and_last_place_the_block_at_either_end() {
        let (_f, c) = queued_three();
        let running = queue::resolve_item(&c.conn, "alpha#1").unwrap();
        queue::set_state(&c.conn, &running.id, queue::QueueState::Running, None).unwrap();
        let moved = tool_queue_move(&c, &args(json!({"ticket": "alpha#3", "first": true})));
        assert_eq!(
            text(&moved),
            "Moved alpha#3 first, ahead of every item not yet started"
        );
        assert_eq!(queued(&c.conn), ["alpha#1", "alpha#3", "alpha#2"]);
        let moved = tool_queue_move(
            &c,
            &args(json!({"ticket": ["alpha#3", "alpha#1"], "last": true})),
        );
        assert_eq!(text(&moved), "Moved alpha#3, alpha#1 last");
        assert_eq!(queued(&c.conn), ["alpha#2", "alpha#3", "alpha#1"]);
    }

    #[test]
    fn a_placed_add_first_reports_the_placement() {
        let (_f, c) = queued_three();
        let added = queue_add(
            &c,
            &args(json!({
                "repo": "alpha", "tickets": ["5", "4"], "first": true, "check": false
            })),
            &NothingMerged,
        );
        let report: Value = serde_json::from_str(&text(&added)).unwrap();
        assert_eq!(report["placed"], json!({"placement": "first"}));
        assert_eq!(
            queued(&c.conn),
            ["alpha#5", "alpha#4", "alpha#1", "alpha#2", "alpha#3"]
        );
    }

    #[test]
    fn two_placements_are_refused_and_change_nothing() {
        let (_f, c) = queued_three();
        for a in [
            json!({"ticket": "alpha#3", "first": true, "last": true}),
            json!({"ticket": "alpha#3", "first": true, "after": "alpha#1"}),
        ] {
            let r = tool_queue_move(&c, &args(a.clone()));
            assert!(err_text(&r).contains("only one"), "{a}: {}", err_text(&r));
        }
        let r = queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": ["4"], "first": true, "last": true})),
            &NothingMerged,
        );
        assert!(err_text(&r).contains("only one"), "{}", err_text(&r));
        assert_eq!(queued(&c.conn), ["alpha#1", "alpha#2", "alpha#3"]);
    }

    #[test]
    fn add_status_and_remove_round_trip_without_gh() {
        let (_f, c) = seeded();
        let added = queue_add(
            &c,
            &args(json!({
                "repo": "alpha", "tickets": "1,2", "base": "release/1.0", "check": false
            })),
            &NothingMerged,
        );
        let report: Value = serde_json::from_str(&text(&added)).unwrap();
        assert_eq!(report["added"].as_array().unwrap().len(), 2);
        assert_eq!(report["checking"], json!([]));
        assert_eq!(report["added"][0]["base_branch"], "release/1.0");
        assert_eq!(report["base_branch"], "release/1.0");
        assert!(report.get("base_note").is_none(), "{report}");

        let again = queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": ["1"]})),
            &NothingMerged,
        );
        let report: Value = serde_json::from_str(&text(&again)).unwrap();
        assert_eq!(report["skipped"][0]["reason"], "already queued");

        let status = status_json(&c, false);
        assert_eq!(status["items"].as_array().unwrap().len(), 2);
        assert_eq!(status["items"][0]["state"], "ready");

        let bad = tool_queue_remove(&c, &args(json!({"tickets": ["alpha#1", "alpha#99"]})));
        assert_eq!(bad.is_error, Some(true));
        let removed = tool_queue_remove(&c, &args(json!({"tickets": ["alpha#1"]})));
        assert!(text(&removed).contains("alpha#1"));
        let status = status_json(&c, false);
        assert_eq!(status["items"].as_array().unwrap().len(), 1);
        assert!(tool_queue_remove(&c, &args(json!({}))).is_error == Some(true));
    }

    #[test]
    fn status_reports_the_run_status_of_a_finished_run() {
        let (_f, c) = seeded();
        text(&queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": "1,2", "check": false})),
            &NothingMerged,
        ));
        conductor_core::test_helpers::insert_test_wf_run(
            &c.conn,
            "run1",
            "ticket-to-pr",
            "completed",
            None,
        );
        let item = queue::resolve_item(&c.conn, "alpha#1").unwrap();
        queue::edit_item(&c.conn, &item.id, |item| {
            item.state = queue::QueueState::Running;
            item.workflow_run_id = Some("run1".into());
        })
        .unwrap();

        // No runner: the item stays `running`, and its run's status shows (#3951).
        let status = status_json(&c, false);
        assert_eq!(status["items"][0]["state"], "running");
        assert_eq!(status["items"][0]["run_status"], "completed");
        let second = status["items"][1].as_object().unwrap();
        assert!(second.contains_key("run_status"));
        assert!(second["run_status"].is_null());
    }

    /// `waiting_gate` and the person request both name the child run that holds the gate (#4002).
    #[test]
    fn status_names_the_run_and_step_of_a_gate_in_a_child_run() {
        use conductor_core::test_helpers::{seed_item_at_gate, GateIn};
        let (_f, c) = seeded();
        let run_id = seed_item_at_gate(&c.conn, "r1", "1", GateIn::ChildRun);
        let status = status_json(&c, false);
        let item = &status["items"][0];
        assert_ne!(item["workflow_run_id"], run_id.as_str());
        assert_eq!(item["waiting_gate"]["run_id"], run_id.as_str());
        assert_eq!(item["waiting_gate"]["step_id"], "gate-1");
        let gate = json!({"run_id": run_id, "step_id": "gate-1"});
        assert_eq!(item["person_request"]["gate"], gate);
    }

    #[test]
    fn add_checks_the_tickets_unless_check_is_false_or_the_repo_turns_it_off() {
        let (_f, mut c) = seeded();
        let added = queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": ["1"]})),
            &NothingMerged,
        );
        let report: Value = serde_json::from_str(&text(&added)).unwrap();
        assert_eq!(report["checking"], json!(["alpha#1"]));
        let status = status_json(&c, false);
        assert_eq!(status["items"][0]["check"]["state"], "due");
        // Not ready before its check passes.
        assert_eq!(status["items"][0]["state"], "pending");

        let unchecked = queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": ["2"], "check": false})),
            &NothingMerged,
        );
        let report: Value = serde_json::from_str(&text(&unchecked)).unwrap();
        assert_eq!(report["checking"], json!([]));
        assert!(status_json(&c, false)["items"][1]["check"].is_null());

        tool_queue_remove(&c, &args(json!({"tickets": ["alpha#2"]})));
        c.config.repos.insert(
            "alpha".into(),
            conductor_core::config::RepoUserSettings {
                queue_check: Some(false),
                ..Default::default()
            },
        );
        let off = queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": ["2"]})),
            &NothingMerged,
        );
        let report: Value = serde_json::from_str(&text(&off)).unwrap();
        assert_eq!(report["checking"], json!([]));
    }

    #[test]
    fn clear_previews_then_removes_and_keeps_in_flight_items() {
        let (_f, c) = seeded();
        queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": "1,2"})),
            &NothingMerged,
        );
        let two = queue::resolve_item(&c.conn, "alpha#2").unwrap();
        queue::set_state(&c.conn, &two.id, queue::QueueState::Running, None).unwrap();

        let preview: Value = serde_json::from_str(&text(&tool_queue_clear(
            &c,
            &args(json!({"dry_run": true})),
        )))
        .unwrap();
        assert_eq!(preview["dry_run"], true);
        assert_eq!(preview["removed"][0]["ticket_source_id"], "1");
        assert_eq!(queue::list_items(&c.conn).unwrap().len(), 2);

        let cleared: Value = serde_json::from_str(&text(&tool_queue_clear(
            &c,
            &args(json!({"repo": "alpha"})),
        )))
        .unwrap();
        assert_eq!(cleared["dry_run"], false);
        assert_eq!(cleared["removed"].as_array().unwrap().len(), 1);
        assert_eq!(cleared["in_flight"][0]["ticket_source_id"], "2");
        let left = queue::list_items(&c.conn).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, two.id);

        let unknown = tool_queue_clear(&c, &args(json!({"repo": "nope"})));
        assert_eq!(unknown.is_error, Some(true));
    }

    #[test]
    fn status_leaves_out_and_counts_finished_items_unless_all() {
        let (_f, c) = seeded();
        TicketSyncer::new(&c.conn)
            .upsert_tickets("r1", &[make_ticket("3", "three")])
            .unwrap();
        queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": "1,2,3"})),
            &NothingMerged,
        );
        for (label, state) in [
            ("alpha#1", queue::QueueState::Merged),
            ("alpha#2", queue::QueueState::Closed),
        ] {
            let item = queue::resolve_item(&c.conn, label).unwrap();
            queue::set_state(&c.conn, &item.id, state, None).unwrap();
        }

        let status = status_json(&c, false);
        assert_eq!(status["items"].as_array().unwrap().len(), 1);
        assert_eq!(status["items"][0]["ticket"], "3");
        assert_eq!(status["finished_hidden"], 2);

        let status = status_json(&c, true);
        assert_eq!(status["items"].as_array().unwrap().len(), 3);
        assert_eq!(status["finished_hidden"], 0);
    }

    #[test]
    fn approve_refuses_an_item_that_is_not_waiting_for_a_sign_off() {
        let (_f, c) = seeded();
        queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": ["1"], "check": false})),
            &NothingMerged,
        );
        let refused = tool_queue_approve(&c, &args(json!({"ticket": "alpha#1"})));
        assert!(
            err_text(&refused).contains("not waiting for a sign-off"),
            "{}",
            err_text(&refused)
        );
        let missing = tool_queue_approve(&c, &args(json!({})));
        assert!(err_text(&missing).contains("ticket"));
        let unknown = tool_queue_approve(&c, &args(json!({"ticket": "alpha#99"})));
        assert_eq!(unknown.is_error, Some(true));
    }

    #[test]
    fn status_of_an_empty_queue_is_an_empty_list() {
        let (_f, c) = make_test_conductor();
        let status = status_json(&c, false);
        assert_eq!(status["items"].as_array().unwrap().len(), 0);
        assert_eq!(status["finished_hidden"], 0);
        assert_eq!(status["runner"]["running"], false);
    }

    #[test]
    fn stop_reaches_a_live_runner_and_says_so_when_there_is_none() {
        let (_f, c) = make_test_conductor();
        assert!(text(&tool_queue_stop(&c)).contains("No queue runner is running"));

        // This (live) process is the runner. The tools read the real clock (#4448).
        let lease = chrono::Duration::hours(1);
        queue::seed_runner_at(
            &c.conn,
            std::process::id(),
            "test",
            lease,
            chrono::Utc::now(),
        );
        let status = status_json(&c, false);
        assert_eq!(status["runner"]["running"], true);
        assert_eq!(status["runner"]["pid"], std::process::id());

        let stopped = text(&tool_queue_stop(&c));
        assert!(
            stopped.contains(&std::process::id().to_string()),
            "{stopped}"
        );
        let status = status_json(&c, false);
        assert!(status["runner"]["stop_requested_at"].is_string());
    }

    /// Park the queue item of `ticket` in `repo` by hand.
    fn park(c: &Conductor, label: &str, from: queue::ParkedFrom, on: Option<&str>) -> String {
        let item = queue::resolve_item(&c.conn, label).unwrap();
        let reason = "failed at verify";
        queue::park_item(&c.conn, &item.id, reason, from, on, None, None).unwrap();
        item.id
    }

    #[test]
    fn retry_refuses_an_item_that_did_not_fail_and_a_missing_ticket() {
        let (_f, c) = seeded();
        queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": ["1"]})),
            &NothingMerged,
        );
        let refused = tool_queue_retry(&c, &args(json!({"ticket": "alpha#1"})));
        assert!(
            err_text(&refused).contains("not failed"),
            "{}",
            err_text(&refused)
        );
        let missing = tool_queue_retry(&c, &args(json!({})));
        assert!(err_text(&missing).contains("ticket"));
        let unknown = tool_queue_retry(&c, &args(json!({"ticket": "alpha#99"})));
        assert_eq!(unknown.is_error, Some(true));
    }

    #[test]
    fn retry_requeues_a_parked_run_and_releases_its_dependent() {
        let (_f, c) = seeded();
        queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": "1,2"})),
            &NothingMerged,
        );
        let t1 = queue::resolve_item(&c.conn, "alpha#1").unwrap().ticket_id;
        let t2 = queue::resolve_item(&c.conn, "alpha#2").unwrap().ticket_id;
        conductor_core::test_helpers::insert_blocks_edge(&c.conn, &t1, &t2);
        let root = park(&c, "alpha#1", queue::ParkedFrom::Run, None);
        queue::parking::reconcile_parked(&c.conn).unwrap();
        assert_eq!(
            queue::resolve_item(&c.conn, "alpha#2").unwrap().parked_on,
            Some(root)
        );

        let msg = text(&tool_queue_retry(
            &c,
            &args(json!({"ticket": "alpha#1", "action": "start_over"})),
        ));
        assert!(
            msg.contains("alpha#1") && msg.contains("alpha#2") && msg.contains("pending"),
            "{msg}"
        );
        let one = queue::resolve_item(&c.conn, "alpha#1").unwrap();
        assert_eq!(one.state, queue::QueueState::Pending);
        assert_eq!(one.parked_from, None);
        let two = queue::resolve_item(&c.conn, "alpha#2").unwrap();
        assert_eq!(two.state, queue::QueueState::Pending);
        assert_eq!(two.parked_on, None);
    }

    #[test]
    fn retry_takes_an_action() {
        let (_f, c) = seeded();
        queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": ["1"]})),
            &NothingMerged,
        );
        park(&c, "alpha#1", queue::ParkedFrom::Run, None);
        let unknown = tool_queue_retry(&c, &args(json!({"ticket": "alpha#1", "action": "nope"})));
        assert!(
            err_text(&unknown).contains("unknown action 'nope'"),
            "{}",
            err_text(&unknown)
        );
        // A plain failure has nothing to close as fixed; nothing is written.
        let refused = tool_queue_retry(
            &c,
            &args(json!({"ticket": "alpha#1", "action": "close_as_fixed"})),
        );
        assert!(
            err_text(&refused).contains("didn't find it already fixed"),
            "{}",
            err_text(&refused)
        );
        assert_eq!(
            queue::resolve_item(&c.conn, "alpha#1").unwrap().state,
            queue::QueueState::Parked
        );
        let mixed = tool_queue_retry(
            &c,
            &args(json!({"ticket": "alpha#1", "action": "start_over", "from_step": "verify"})),
        );
        assert!(err_text(&mixed).contains("from_step applies only"));
        text(&tool_queue_retry(
            &c,
            &args(json!({"ticket": "alpha#1", "action": "start_over"})),
        ));
        assert_eq!(
            queue::resolve_item(&c.conn, "alpha#1").unwrap().state,
            queue::QueueState::Pending
        );
    }

    /// `max_turns` (#4089): 0, one without `from_step` and one with another action are refused
    /// with a clear message, and nothing is retried.
    #[test]
    fn retry_refuses_a_max_turns_that_cannot_hold() {
        let (_f, c) = seeded();
        queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": ["1"]})),
            &NothingMerged,
        );
        park(&c, "alpha#1", queue::ParkedFrom::Run, None);
        let refused = |extra: Value| {
            let mut a = args(json!({"ticket": "alpha#1"}));
            a.extend(extra.as_object().unwrap().clone());
            err_text(&tool_queue_retry(&c, &a))
        };
        let zero = refused(json!({"from_step": "implement", "max_turns": 0}));
        assert!(zero.contains("--max-turns must be at least 1"), "{zero}");
        let no_step = refused(json!({"max_turns": 500}));
        assert!(
            no_step.contains("--max-turns needs --from-step"),
            "{no_step}"
        );
        let start_over = refused(json!({"action": "start_over", "max_turns": 500}));
        assert!(start_over.contains("--start-over"), "{start_over}");
        let not_a_number = refused(json!({"from_step": "implement", "max_turns": -1}));
        assert!(not_a_number.contains("whole number"), "{not_a_number}");
        assert_eq!(
            queue::resolve_item(&c.conn, "alpha#1").unwrap().state,
            queue::QueueState::Parked
        );
    }

    #[test]
    fn retry_after_waits_for_another_item_and_refuses_an_unqueued_one() {
        let (_f, c) = seeded();
        queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": "1,2"})),
            &NothingMerged,
        );
        park(&c, "alpha#1", queue::ParkedFrom::Run, None);

        let refused = tool_queue_retry(
            &c,
            &args(json!({"ticket": "alpha#1", "after": "alpha#9", "action": "start_over"})),
        );
        assert!(
            err_text(&refused).contains("queue it first"),
            "{}",
            err_text(&refused)
        );
        let refused = tool_queue_retry(
            &c,
            &args(json!({"ticket": "alpha#1", "after": "alpha#1", "action": "start_over"})),
        );
        assert!(
            err_text(&refused).contains("itself"),
            "{}",
            err_text(&refused)
        );

        let msg = text(&tool_queue_retry(
            &c,
            &args(json!({"ticket": "alpha#1", "after": "alpha#2", "action": "start_over"})),
        ));
        assert!(msg.contains("waits for alpha#2 to merge"), "{msg}");
        let status = status_json(&c, false);
        let one = &status["items"][0];
        assert_eq!(one["state"], "pending");
        assert_eq!(one["needs_person"], false);
        assert_eq!(one["waiting_after"]["ticket"], "2");
        assert_eq!(one["waiting_after"]["action"], "start_over");
    }

    #[test]
    fn the_recap_is_cores() {
        let (_f, c) = seeded();
        let queued = "2026-12-24T10:00:00Z".parse().unwrap();
        queue::insert_merged_ticket(&c.conn, "r1", "7", "main", queued);
        let now: chrono::DateTime<chrono::Utc> = "2026-12-25T08:00:00Z".parse().unwrap();
        for (given, since, repo) in [
            (json!({}), "2026-12-24T20:00:00Z", None),
            (
                json!({"since": "1d", "repo": "alpha"}),
                "2026-12-24T08:00:00Z",
                Some("alpha"),
            ),
        ] {
            let shown: Value =
                serde_json::from_str(&text(&queue_recap_at(&c, &args(given), now))).unwrap();
            let since = since.parse().unwrap();
            let core = queue::queue_recap(&c.conn, &c.config, since, repo, now).unwrap();
            assert_eq!(shown, serde_json::to_value(core).unwrap(), "{repo:?}");
        }
        let one_day = queue_recap_at(&c, &args(json!({"since": "1d"})), now);
        let shown: Value = serde_json::from_str(&text(&one_day)).unwrap();
        assert_eq!(shown["merged"][0]["ticket"], "7");
        assert!(
            err_text(&queue_recap_at(&c, &args(json!({"since": "soon"})), now))
                .contains("RFC 3339")
        );
    }

    /// The actor of each recorded action of the database, oldest first, with its kind.
    fn actors(c: &Conductor) -> Vec<(String, String)> {
        let mut stmt = c
            .conn
            .prepare("SELECT actor, kind FROM queue_actions ORDER BY at, id")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|row: rusqlite::Result<(String, String)>| row.unwrap())
            .collect()
    }

    #[test]
    fn an_mcp_tool_records_its_action_as_an_agents() {
        let (_f, c) = seeded();
        queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": "1"})),
            &NothingMerged,
        );
        park(&c, "alpha#1", queue::ParkedFrom::Run, None);
        let marked = tool_queue_fixing(&c, &args(json!({"ticket": "alpha#1", "note": "on it"})));
        text(&marked);
        text(&tool_queue_fixing(
            &c,
            &args(json!({"ticket": "alpha#1", "clear": true})),
        ));
        // A refused one records nothing.
        let refused = tool_queue_fixing(&c, &args(json!({"ticket": "alpha#1", "clear": true})));
        assert_eq!(refused.is_error, Some(true));
        assert_eq!(
            actors(&c),
            [
                ("agent".to_string(), "fixing".to_string()),
                ("agent".to_string(), "fixing_clear".to_string()),
            ]
        );
    }

    #[test]
    fn fixing_marks_a_failed_item_and_clear_removes_the_mark() {
        let (_f, c) = seeded();
        queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": "1,2"})),
            &NothingMerged,
        );
        park(&c, "alpha#1", queue::ParkedFrom::Run, None);

        let missing = tool_queue_fixing(&c, &args(json!({"ticket": "alpha#1"})));
        assert!(
            err_text(&missing).contains("note"),
            "{}",
            err_text(&missing)
        );
        let both = tool_queue_fixing(
            &c,
            &args(json!({"ticket": "alpha#1", "note": "x", "clear": true})),
        );
        assert_eq!(both.is_error, Some(true));
        let too_long = tool_queue_fixing(
            &c,
            &args(json!({"ticket": "alpha#1", "note": "x", "hours": 25})),
        );
        assert!(
            err_text(&too_long).contains("24"),
            "{}",
            err_text(&too_long)
        );
        let not_failed = tool_queue_fixing(&c, &args(json!({"ticket": "alpha#2", "note": "x"})));
        assert!(
            err_text(&not_failed).contains("not failed"),
            "{}",
            err_text(&not_failed)
        );

        let msg = text(&tool_queue_fixing(
            &c,
            &args(json!({"ticket": "alpha#1", "note": "fixing it on the PR", "hours": 2})),
        ));
        assert!(msg.contains("Marked alpha#1 as being fixed"), "{msg}");
        let status = status_json(&c, false);
        let one = &status["items"][0];
        assert_eq!(one["state"], "parked");
        assert_eq!(one["needs_person"], false);
        assert_eq!(one["being_fixed"]["note"], "fixing it on the PR");

        let msg = text(&tool_queue_fixing(
            &c,
            &args(json!({"ticket": "alpha#1", "clear": true})),
        ));
        assert!(msg.contains("failed again"), "{msg}");
        let status = status_json(&c, false);
        assert_eq!(status["items"][0]["needs_person"], true);
        assert!(status["items"][0]["being_fixed"].is_null());
    }

    #[test]
    fn hold_holds_an_item_after_another_and_clear_ends_it() {
        let (_f, c) = seeded();
        TicketSyncer::new(&c.conn)
            .upsert_tickets("r1", &[make_ticket("3", "three")])
            .unwrap();
        queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": "1,2,3"})),
            &NothingMerged,
        );
        park(&c, "alpha#3", queue::ParkedFrom::Run, None);

        let missing = tool_queue_hold(&c, &args(json!({"ticket": "alpha#1"})));
        assert!(
            err_text(&missing).contains("after"),
            "{}",
            err_text(&missing)
        );
        let both = tool_queue_hold(
            &c,
            &args(json!({"ticket": "alpha#1", "after": "alpha#2", "clear": true})),
        );
        assert_eq!(both.is_error, Some(true));
        let failed = tool_queue_hold(&c, &args(json!({"ticket": "alpha#3", "after": "alpha#2"})));
        assert!(
            err_text(&failed).contains("retry alpha#3 --after"),
            "{}",
            err_text(&failed)
        );
        let itself = tool_queue_hold(&c, &args(json!({"ticket": "alpha#1", "after": "alpha#1"})));
        assert!(
            err_text(&itself).contains("itself"),
            "{}",
            err_text(&itself)
        );

        let msg = text(&tool_queue_hold(
            &c,
            &args(json!({"ticket": "alpha#1", "after": "alpha#2"})),
        ));
        assert!(
            msg.contains("Held alpha#1's merge until alpha#2 merges"),
            "{msg}"
        );
        let status = status_json(&c, false);
        let one = &status["items"][0];
        assert_eq!(one["needs_person"], false);
        assert_eq!(one["waiting_after"]["ticket"], "2");
        assert_eq!(one["waiting_after"]["hold"], true);
        assert_eq!(one["waiting_after"]["action"], "merge_again");

        let msg = text(&tool_queue_hold(
            &c,
            &args(json!({"ticket": "alpha#1", "clear": true})),
        ));
        assert!(msg.contains("Ended the hold"), "{msg}");
        assert!(status_json(&c, false)["items"][0]["waiting_after"].is_null());
        let again = tool_queue_hold(&c, &args(json!({"ticket": "alpha#1", "clear": true})));
        assert!(err_text(&again).contains("no hold"), "{}", err_text(&again));
    }

    #[test]
    fn retry_refuses_a_dependency_park_and_names_its_root() {
        let (_f, c) = seeded();
        queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": "1,2"})),
            &NothingMerged,
        );
        let root = park(&c, "alpha#1", queue::ParkedFrom::Run, None);
        park(
            &c,
            "alpha#2",
            queue::ParkedFrom::Dependency,
            Some(root.as_str()),
        );
        let refused = tool_queue_retry(&c, &args(json!({"ticket": "alpha#2"})));
        assert!(
            err_text(&refused).contains("waits on alpha#1; retry that instead"),
            "{}",
            err_text(&refused)
        );
    }

    #[test]
    fn wait_returns_the_parked_item_and_notes_a_capped_timeout() {
        let (_f, c) = seeded();
        queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": "1,2"})),
            &NothingMerged,
        );
        park(&c, "alpha#1", queue::ParkedFrom::Run, None);

        let result = tool_queue_wait(&c, &args(json!({"repo": ["alpha"]})), None);
        let json: Value = serde_json::from_str(&text(&result)).unwrap();
        assert_eq!(json["outcome"], "parked");
        assert_eq!(json["items"].as_array().unwrap().len(), 1);
        assert_eq!(json["items"][0]["ticket"], "1");
        assert_eq!(json["items"][0]["parked_reason"], "failed at verify");
        assert_eq!(json["items"][0]["parked_from"], "run");
        assert_eq!(
            json["items"][0]["retry"]["options"][0]["action"],
            "start_over"
        );
        assert!(json.get("note").is_none());

        let result = tool_queue_wait(&c, &args(json!({"timeout_secs": 999_999})), None);
        let json: Value = serde_json::from_str(&text(&result)).unwrap();
        let note = json["note"].as_str().unwrap();
        assert!(note.contains("call conductor_queue_wait again"), "{note}");
    }

    /// `exit_on` takes the events `--exit-on` does, as an array or comma-separated (#4174).
    #[test]
    fn wait_ends_only_on_the_events_of_exit_on() {
        let (_f, c) = seeded();
        queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": "1,2"})),
            &NothingMerged,
        );
        park(&c, "alpha#1", queue::ParkedFrom::Run, None);

        let wait = |exit_on: Value| -> Value {
            let call = json!({"repo": "alpha", "timeout_secs": 0, "exit_on": exit_on});
            let result = tool_queue_wait(&c, &args(call), None);
            serde_json::from_str(&text(&result)).unwrap()
        };
        assert_eq!(wait(json!(["gate", "parked"]))["outcome"], "parked");
        assert_eq!(wait(json!("gate,parked"))["outcome"], "parked");
        let json = wait(json!(["gate"]));
        assert_eq!(json["outcome"], "timeout");
        assert!(json["items"].as_array().unwrap().is_empty());

        let refused = tool_queue_wait(&c, &args(json!({"exit_on": ["gate", "bogus"]})), None);
        let msg = err_text(&refused);
        assert!(msg.contains("unknown event `bogus`"), "{msg}");
        assert!(msg.contains("runner-gone"), "{msg}");
    }

    /// With the items of the next release waiting for alpha's 0.30.0, which is ready, the wait
    /// returns `release_ready` with the release in `releases` (#4748), once, and a wait whose
    /// `exit_on` leaves the event out doesn't use up the report.
    #[test]
    fn wait_returns_release_ready_for_a_release_ready_to_ship() {
        let (_f, c) = seeded();
        queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": "1,2"})),
            &NothingMerged,
        );
        queue::seed_runner(
            &c.conn,
            std::process::id(),
            "test",
            chrono::Duration::hours(1),
        );
        queue::seed_ready_release(
            &c.conn,
            queue::release_wait::QueueRelease {
                repo: "alpha".into(),
                version: "0.30.0".into(),
                state: "no release PR from release/0.30.0 into main yet".into(),
                shipped: false,
                ready: true,
                open_issues: Vec::new(),
                not_queued: Vec::new(),
                waiting: vec!["alpha#1".into(), "alpha#2".into()],
                queued: None,
            },
            "r1",
            &["7"],
        );
        let wait = |call: Value| -> Value {
            let result = tool_queue_wait(&c, &args(call), None);
            serde_json::from_str(&text(&result)).unwrap()
        };

        let json = wait(json!({"repo": "alpha", "timeout_secs": 0, "exit_on": ["gate"]}));
        assert_eq!(json["outcome"], "timeout");
        assert_eq!(json["releases"][0]["version"], "0.30.0");

        let json = wait(json!({"repo": "alpha", "timeout_secs": 0}));
        assert_eq!(json["outcome"], "release_ready");
        assert_eq!(json["remaining"], 2);
        let release = &json["releases"][0];
        assert_eq!(release["repo"], "alpha");
        assert_eq!(release["version"], "0.30.0");
        assert_eq!(release["ready"], true);
        assert_eq!(release["shipped"], false);
        assert_eq!(release["waiting"], json!(["alpha#1", "alpha#2"]));

        assert_eq!(
            wait(json!({"repo": "alpha", "timeout_secs": 0}))["outcome"],
            "timeout"
        );
    }

    /// `cost_cap` returns `over_cost` as `--cost-cap` does (#3998), as a number or a string.
    #[test]
    fn wait_returns_over_cost_for_an_item_over_the_cost_cap() {
        let (_f, c) = seeded();
        queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": "1"})),
            &NothingMerged,
        );
        let item = queue::resolve_item(&c.conn, "alpha#1").unwrap();
        conductor_core::test_helpers::insert_test_wf_run(
            &c.conn,
            "run1",
            "ticket-to-pr",
            "running",
            None,
        );
        c.conn
            .execute_batch(
                "UPDATE workflow_runs SET parent_run_id = 'run1-agent' WHERE id = 'run1';
                 INSERT INTO agent_runs (id, worktree_id, prompt, status, started_at, ended_at,
                     cost_usd, parent_run_id)
                 VALUES ('agent1', 'w', 'p', 'completed', '2026-01-01T00:00:00Z',
                     '2026-01-01T00:01:00Z', 25.5, 'run1-agent');",
            )
            .unwrap();
        queue::set_run(&c.conn, &item.id, "run1").unwrap();
        queue::set_state(&c.conn, &item.id, queue::QueueState::Running, None).unwrap();

        let wait = |call: Value| -> Value {
            let result = tool_queue_wait(&c, &args(call), None);
            serde_json::from_str(&text(&result)).unwrap()
        };
        for cap in [json!(20), json!("20")] {
            let json = wait(json!({"timeout_secs": 0, "cost_cap": cap}));
            assert_eq!(json["outcome"], "over_cost", "{json}");
            assert_eq!(json["cost_cap"], 20.0);
            assert_eq!(json["items"][0]["cause"], "over_cost");
            assert_eq!(json["items"][0]["run_id"], "run1");
            assert_eq!(json["items"][0]["cost_usd"], 25.5);
        }
        // Under a higher cap the item is only left to run, with no runner live.
        let json = wait(json!({"timeout_secs": 0, "cost_cap": 30}));
        assert_eq!(json["outcome"], "runner_gone");
        assert!(json["items"][0]["cost_usd"].is_null());

        for bad in [json!(-1), json!("lots"), json!(true)] {
            let call = json!({"timeout_secs": 0, "cost_cap": bad});
            let refused = tool_queue_wait(&c, &args(call), None);
            let msg = err_text(&refused);
            assert!(msg.contains("cost_cap: "), "{msg}");
        }
    }

    /// A running item whose script says that it waits for a person gives `script_waiting`, with
    /// the script's message, after a failed item (#4616).
    #[test]
    fn wait_returns_script_waiting_for_a_script_that_waits_for_a_person() {
        let (_f, c) = seeded();
        queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": "1,2"})),
            &NothingMerged,
        );
        let item = queue::resolve_item(&c.conn, "alpha#1").unwrap();
        let th = conductor_core::test_helpers::insert_test_wf_run;
        th(&c.conn, "run1", "ticket-to-pr", "running", None);
        conductor_core::test_helpers::insert_test_wf_step(
            &c.conn,
            "step1",
            "run1",
            "verify",
            "script",
            "running",
            0,
            &chrono::Utc::now().to_rfc3339(),
            None,
            None,
        );
        let message = "Allow access in the dialog on this Mac";
        let wait =
            json!({"kind": "person", "message": message, "since_at": "2026-01-01T00:03:00Z"});
        c.conn
            .execute(
                "UPDATE workflow_run_steps SET script_wait = ?1 WHERE id = 'step1'",
                [wait.to_string()],
            )
            .unwrap();
        queue::set_run(&c.conn, &item.id, "run1").unwrap();
        queue::set_state(&c.conn, &item.id, queue::QueueState::Running, None).unwrap();

        let wait = |call: Value| -> Value {
            let result = tool_queue_wait(&c, &args(call), None);
            serde_json::from_str(&text(&result)).unwrap()
        };
        let json = wait(json!({"timeout_secs": 0}));
        assert_eq!(json["outcome"], "script_waiting", "{json}");
        assert_eq!(json["items"][0]["ticket"], "1");
        assert_eq!(json["items"][0]["cause"], "script_wait");
        assert_eq!(json["items"][0]["script_wait"]["message"], message);
        assert_eq!(json["items"][0]["run_id"], "run1");

        park(&c, "alpha#2", queue::ParkedFrom::Run, None);
        assert_eq!(wait(json!({"timeout_secs": 0}))["outcome"], "parked");
        let json = wait(json!({"timeout_secs": 0, "exit_on": "script-wait"}));
        assert_eq!(json["outcome"], "script_waiting", "{json}");
    }

    /// `ignore` takes the tickets `--ignore` does, as an array or comma-separated (#4302).
    #[test]
    fn wait_goes_on_past_the_items_of_ignore() {
        let (_f, c) = seeded();
        queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": "1,2"})),
            &NothingMerged,
        );
        park(&c, "alpha#1", queue::ParkedFrom::Run, None);

        let wait = |ignore: Value| -> Value {
            // Without `runner-gone`: no runner is live here.
            let events = ["gate", "parked", "done"];
            let call = json!({"timeout_secs": 0, "exit_on": events, "ignore": ignore});
            let result = tool_queue_wait(&c, &args(call), None);
            serde_json::from_str(&text(&result)).unwrap()
        };
        let json = wait(json!([]));
        assert_eq!(json["outcome"], "parked");
        assert_eq!(json["items"][0]["ignored"], false);
        assert_eq!(json["nothing_to_ignore"], json!([]));
        for ignore in [json!(["alpha#1", "2"]), json!("alpha#1,2")] {
            let json = wait(ignore);
            assert_eq!(json["outcome"], "timeout");
            assert_eq!(json["remaining"], 1);
            assert_eq!(json["items"].as_array().unwrap().len(), 1);
            assert_eq!(json["items"][0]["ticket"], "1");
            assert_eq!(json["items"][0]["cause"], "parked");
            assert_eq!(json["items"][0]["ignored"], true);
            assert_eq!(json["nothing_to_ignore"], json!(["alpha#2"]));
        }

        let refused = tool_queue_wait(&c, &args(json!({"ignore": ["alpha#99"]})), None);
        let msg = err_text(&refused);
        assert!(msg.contains("no queue item matches 'alpha#99'"), "{msg}");
    }

    /// A known ticket with no queue item is named in `nothing_to_ignore`, as `--ignore` does
    /// (#4510). An unknown ticket and a bare number with no queue item are still errors.
    #[test]
    fn wait_names_an_ignored_ticket_that_isnt_queued() {
        let (_f, c) = seeded();
        queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": "1,2"})),
            &NothingMerged,
        );
        park(&c, "alpha#1", queue::ParkedFrom::Run, None);
        // alpha#2 stays queued; alpha#3 is synced but has no queue item.
        TicketSyncer::new(&c.conn)
            .upsert_tickets("r1", &[make_ticket("3", "three")])
            .unwrap();

        let events = ["gate", "parked", "done"];
        let call = json!({"timeout_secs": 0, "exit_on": events, "ignore": ["alpha#1", "alpha#3"]});
        let result = tool_queue_wait(&c, &args(call), None);
        let json: Value = serde_json::from_str(&text(&result)).unwrap();
        assert_eq!(json["outcome"], "timeout");
        assert_eq!(json["items"][0]["ticket"], "1");
        assert_eq!(json["items"][0]["ignored"], true);
        assert_eq!(json["nothing_to_ignore"], json!(["alpha#3"]));

        for spec in ["alpha#99", "3"] {
            let refused = tool_queue_wait(&c, &args(json!({"ignore": [spec]})), None);
            let msg = err_text(&refused);
            assert!(
                msg.contains(&format!("no queue item matches '{spec}'")),
                "{msg}"
            );
        }
    }

    /// `since` takes the `cursor` of an earlier result, as `--since` does (#4517).
    #[test]
    fn wait_with_since_goes_on_past_what_its_cursor_reported() {
        let (_f, c) = seeded();
        queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": "1,2"})),
            &NothingMerged,
        );
        park(&c, "alpha#1", queue::ParkedFrom::Run, None);

        let wait = |since: Value| -> Value {
            // Without `runner-gone`: no runner is live here.
            let events = ["gate", "parked", "done"];
            let call = json!({"timeout_secs": 0, "exit_on": events, "since": since});
            let result = tool_queue_wait(&c, &args(call), None);
            serde_json::from_str(&text(&result)).unwrap()
        };
        let first = wait(json!(""));
        assert_eq!(first["outcome"], "parked");
        assert_eq!(first["items"][0]["seen"], false);
        let cursor = first["cursor"].as_str().unwrap();
        assert!(cursor.starts_with("c1."), "{cursor}");

        let json = wait(json!(cursor));
        assert_eq!(json["outcome"], "timeout");
        assert_eq!(json["remaining"], 1);
        assert_eq!(json["items"][0]["ticket"], "1");
        assert_eq!(json["items"][0]["seen"], true);
        assert_eq!(json["items"][0]["ignored"], false);
        assert!(json["cursor"].as_str().unwrap().starts_with("c1."));

        let call = json!({"timeout_secs": 0, "since": "junk"});
        let refused = tool_queue_wait(&c, &args(call), None);
        let msg = err_text(&refused);
        assert!(msg.contains("start the wait without --since"), "{msg}");
    }

    #[test]
    fn wait_refuses_an_unknown_repo() {
        let (_f, c) = seeded();
        let result = tool_queue_wait(&c, &args(json!({"repo": "alpha,nope"})), None);
        assert!(err_text(&result).contains("nope"), "{}", err_text(&result));
    }

    /// The text of an agent's refusal, which starts with the MCP error code (#3999).
    fn agent_refusal(r: &CallToolResult) -> String {
        let text = err_text(r);
        assert!(text.starts_with("agent_not_allowed: "), "{text}");
        text
    }

    /// [`seeded`] with alpha#1 queued and failed.
    fn with_a_failed_item() -> (TestDb, Conductor) {
        let (f, c) = seeded();
        queue_add(
            &c,
            &args(json!({"repo": "alpha", "tickets": "1"})),
            &NothingMerged,
        );
        park(&c, "alpha#1", queue::ParkedFrom::Run, None);
        (f, c)
    }

    /// The registered checkout of `alpha` in [`seeded`].
    fn checkout(f: &TestDb) -> std::path::PathBuf {
        f.path().parent().unwrap().to_path_buf()
    }

    #[test]
    fn an_agents_recheck_needs_answer_holds() {
        use conductor_core::queue::CheckState;
        use conductor_core::test_helpers::queue_fixture as fx;
        let (_f, c) = seeded();
        let item = queue::insert_item(&c.conn, "r1", "1");
        queue::edit_item(&c.conn, &item, |item| {
            item.check = Some(fx::check(CheckState::Passed));
        })
        .unwrap();
        let recheck = || tool_queue_recheck(&c, &args(json!({"ticket": "alpha#1"})));
        let check = || queue::get_item(&c.conn, &item).unwrap().check_state();

        conductor_core::test_helpers::set_watch_mode(&c.conn, "off");
        let refused = agent_refusal(&recheck());
        assert!(refused.contains("watch mode `off`"), "{refused}");
        assert!(refused.contains("`answer_holds`"), "{refused}");
        assert_eq!(
            check(),
            Some(CheckState::Passed),
            "a refusal changes nothing"
        );

        conductor_core::test_helpers::set_watch_mode(&c.conn, "night");
        assert!(text(&recheck()).contains("Checking alpha#1 again"));
        assert_eq!(check(), Some(CheckState::Due));
    }

    /// [`queue::AnswerGithub`] that only counts its calls.
    #[derive(Default)]
    struct CountingGithub {
        calls: std::cell::Cell<usize>,
    }

    impl queue::AnswerGithub for CountingGithub {
        fn post_comment(&self, _: &str, _: &str, _: &str, _: &str) -> Result<Option<String>> {
            self.calls.set(self.calls.get() + 1);
            Ok(None)
        }

        fn fetch_issue(&self, _: &str, _: &str, number: i64) -> Result<TicketInput> {
            self.calls.set(self.calls.get() + 1);
            Ok(make_ticket(&number.to_string(), "ticket"))
        }
    }

    #[test]
    fn an_agents_answer_needs_answer_holds_and_posts_nothing_when_refused() {
        use conductor_core::private_names::FixedVisibility;
        use conductor_core::queue::CheckState;
        use conductor_core::test_helpers::queue_fixture as fx;
        let (_f, c) = seeded();
        let item = queue::insert_item(&c.conn, "r1", "1");
        queue::edit_item(&c.conn, &item, |item| {
            item.check = Some(fx::check(CheckState::Held));
        })
        .unwrap();
        let github = CountingGithub::default();
        let call = json!({"ticket": "alpha#1", "body": "Use the v2 API."});

        conductor_core::test_helpers::set_watch_mode(&c.conn, "off");
        let refused = answer_with(&c, &args(call), &github, &FixedVisibility::default());
        let refused = agent_refusal(&refused);
        assert!(refused.contains("`answer_holds`"), "{refused}");
        assert_eq!(github.calls.get(), 0, "nothing is posted");
        let check = queue::get_item(&c.conn, &item).unwrap().check_state();
        assert_eq!(check, Some(CheckState::Held), "a refusal changes nothing");

        // Both arguments are required.
        let missing = answer_with(
            &c,
            &args(json!({"ticket": "alpha#1"})),
            &github,
            &FixedVisibility::default(),
        );
        assert!(
            err_text(&missing).contains("body"),
            "{}",
            err_text(&missing)
        );
        assert_eq!(github.calls.get(), 0);
    }

    #[test]
    fn an_agents_retry_needs_retry_in_the_mode_and_the_policy() {
        let (f, c) = with_a_failed_item();
        let retry = || {
            tool_queue_retry(
                &c,
                &args(json!({"ticket": "alpha#1", "action": "start_over"})),
            )
        };
        let state = || queue::resolve_item(&c.conn, "alpha#1").unwrap().state;

        conductor_core::test_helpers::set_watch_mode(&c.conn, "off");
        let refused = agent_refusal(&retry());
        assert!(refused.contains("watch mode `off`"), "{refused}");
        assert!(refused.contains("`retry`"), "{refused}");
        assert!(refused.contains("the mode refuses it"), "{refused}");
        assert_eq!(state(), queue::QueueState::Parked);

        conductor_core::test_helpers::set_watch_mode(&c.conn, "night");
        let no_retry = "[queue.agent]\nanswer_holds = true\n";
        conductor_core::test_helpers::write_pipeline_toml(&checkout(&f), no_retry);
        let refused = agent_refusal(&retry());
        assert!(refused.contains("`[queue.agent]` of alpha"), "{refused}");
        assert!(refused.contains("`retry`"), "{refused}");
        assert!(
            refused.contains("the repo's policy refuses it"),
            "{refused}"
        );
        assert_eq!(state(), queue::QueueState::Parked);

        let night = conductor_core::test_helpers::NIGHT_POLICY;
        conductor_core::test_helpers::write_pipeline_toml(&checkout(&f), night);
        text(&retry());
        assert_ne!(state(), queue::QueueState::Parked);
    }

    #[test]
    fn an_agents_fixing_mark_needs_an_attempt_left_and_lasts_at_most_the_longest_of_fixes() {
        let (f, c) = with_a_failed_item();
        // A policy whose marks last at most 30 minutes, under night's hour.
        let policy = conductor_core::test_helpers::NIGHT_POLICY
            .replace("longest = \"1h\"", "longest = \"30m\"");
        assert_ne!(policy, conductor_core::test_helpers::NIGHT_POLICY);
        conductor_core::test_helpers::write_pipeline_toml(&checkout(&f), &policy);
        let mark = || {
            tool_queue_fixing(
                &c,
                &args(json!({"ticket": "alpha#1", "note": "on it", "hours": 4})),
            )
        };
        text(&mark());
        let fixed = queue::resolve_item(&c.conn, "alpha#1")
            .unwrap()
            .being_fixed
            .unwrap();
        let at = |t: &str| chrono::DateTime::parse_from_rfc3339(t).unwrap();
        let minutes = (at(&fixed.until) - at(&fixed.since)).num_minutes();
        assert_eq!(
            minutes, 30,
            "the policy's longest cuts the 4 hours asked for to 30 minutes"
        );

        // Night allows one: the next mark is refused, and the first stays.
        let refused = agent_refusal(&mark());
        assert!(refused.contains("an attempt left in `fixes`"), "{refused}");
        assert!(refused.contains("watch mode `night`"), "{refused}");
        let still = queue::resolve_item(&c.conn, "alpha#1")
            .unwrap()
            .being_fixed
            .unwrap();
        assert_eq!(still, fixed);

        // Clearing the mark isn't limited.
        text(&tool_queue_fixing(
            &c,
            &args(json!({"ticket": "alpha#1", "clear": true})),
        ));
        let refused = agent_refusal(&mark());
        assert!(refused.contains("`fixes`"), "{refused}");
    }

    #[test]
    fn an_agents_sign_off_needs_the_pipeline_kind() {
        let (_f, c) = with_a_failed_item();
        let id = queue::resolve_item(&c.conn, "alpha#1").unwrap().id;
        queue::edit_item(&c.conn, &id, |item| {
            item.parked_from = Some(queue::ParkedFrom::Merge);
            item.sign_off = Some(queue::SignOff::Needed);
        })
        .unwrap();
        let approve = || tool_queue_approve(&c, &args(json!({"ticket": "alpha#1"})));

        conductor_core::test_helpers::set_watch_mode(&c.conn, "day");
        let refused = agent_refusal(&approve());
        assert!(refused.contains("watch mode `day`"), "{refused}");
        assert!(
            refused.contains("`answer_gates` to have pipeline"),
            "{refused}"
        );
        let item = queue::resolve_item(&c.conn, "alpha#1").unwrap();
        assert_eq!(item.sign_off, Some(queue::SignOff::Needed));

        // Night lets it through to the sign-off's own checks.
        conductor_core::test_helpers::set_watch_mode(&c.conn, "night");
        let answer = approve();
        let shown = answer.content[0].as_text().unwrap().text.clone();
        assert!(!shown.starts_with("agent_not_allowed"), "{shown}");
    }

    #[test]
    fn starting_a_held_ticket_anyway_is_a_persons_in_every_mode() {
        use conductor_core::test_helpers::queue_fixture as fx;
        let (_f, c) = seeded();
        let item = queue::insert_item(&c.conn, "r1", "1");
        fx::mark_settling(&c.conn, &item, "2999-01-01T00:00:00Z");
        let refused = agent_refusal(&tool_queue_approve(&c, &args(json!({"ticket": "alpha#1"}))));
        assert!(refused.contains("a person"), "{refused}");
        assert!(refused.contains("night"), "{refused}");
        assert_eq!(
            queue::get_item(&c.conn, &item).unwrap().state,
            queue::QueueState::Parked
        );
    }

    #[test]
    fn the_policy_is_read_from_the_registered_checkout_not_the_items_worktree() {
        let (f, c) = with_a_failed_item();
        // The item's worktree widens the policy; the registered checkout's says no retry.
        let worktree = f.path().parent().unwrap().join("worktree");
        let night = conductor_core::test_helpers::NIGHT_POLICY;
        conductor_core::test_helpers::write_pipeline_toml(&worktree, night);
        conductor_core::test_helpers::insert_test_worktree(
            &c.conn,
            "w1",
            "r1",
            "feat-1",
            worktree.to_str().unwrap(),
        );
        let id = queue::resolve_item(&c.conn, "alpha#1").unwrap().id;
        queue::edit_item(&c.conn, &id, |item| item.worktree_id = Some("w1".into())).unwrap();
        let no_retry = "[queue.agent]\nanswer_holds = true\n";
        conductor_core::test_helpers::write_pipeline_toml(&checkout(&f), no_retry);
        let refused = agent_refusal(&tool_queue_retry(&c, &args(json!({"ticket": "alpha#1"}))));
        assert!(
            refused.contains("the repo's policy refuses it"),
            "{refused}"
        );
    }

    #[test]
    fn the_status_shows_the_watch_mode_and_no_tool_sets_it() {
        let (_f, c) = seeded();
        let mode = &status_json(&c, false)["watch_mode"];
        assert_eq!(mode["mode"], "night");
        assert_eq!(mode["until"], Value::Null);
        assert_eq!(
            mode["limits"]["fixes"],
            json!({ "attempts": 1, "longest": "1h" })
        );
        let names: Vec<String> = super::super::conductor_tools()
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect();
        assert!(
            !names.iter().any(|name| name.contains("watch")),
            "no MCP tool may set the watch mode: {names:?}"
        );
    }

    /// [`seeded`] with repo beta too: alpha#1 on main, alpha#2 on release/1.0, beta#3 on main,
    /// and alpha#7, merged into main.
    fn two_repos_queued() -> (TestDb, Conductor) {
        let (file, c) = seeded();
        insert_test_repo(&c.conn, "r2", "beta", "/tmp/mcp-queue-beta");
        let at = conductor_core::test_helpers::t0();
        queue::insert_item_on_base(&c.conn, "r1", "1", "main", at);
        queue::insert_item_on_base(&c.conn, "r1", "2", "release/1.0", at);
        queue::insert_item_on_base(&c.conn, "r2", "3", "main", at);
        queue::insert_merged_ticket(&c.conn, "r1", "7", "main", at);
        (file, c)
    }

    /// What `conductor queue status --json --open` prints for the same options.
    fn cli_status_json(c: &Conductor, options: &StatusOptions) -> Value {
        use crate::handlers::queue::{render_status, StatusRequest};
        let filter = queue::StatusFilter {
            repos: options.repos.clone(),
            base: options.base.clone(),
            open: true,
        };
        let request = StatusRequest {
            json: true,
            all: false,
            brief: options.brief,
            filter: filter.resolve(&c.conn, &c.config).unwrap(),
        };
        let read = queue::refresh_queue(&c.conn, &c.config, &NothingMerged).unwrap();
        let mode = c
            .config
            .current_watch_mode(&c.conn, chrono::Utc::now())
            .unwrap();
        let text = render_status(
            &c.conn,
            &c.config,
            &request,
            read.entries,
            &read.runner.unwrap(),
            &mode,
            crate::color::Painter::new(false),
        )
        .unwrap();
        serde_json::from_str(&text).unwrap()
    }

    /// The `<repo>#<ticket>` of each item, from the full or the brief JSON.
    fn tickets(json: &Value) -> Vec<String> {
        json["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| match item["repo"].as_str() {
                Some(repo) => format!("{repo}#{}", item["ticket"].as_str().unwrap()),
                None => item["ticket"].as_str().unwrap().to_string(),
            })
            .collect()
    }

    #[test]
    fn the_status_tool_takes_the_cli_options_and_returns_the_same() {
        let (_f, c) = two_repos_queued();
        // The first refresh settles the new items' readiness and moves their `updated_at`, which
        // the status it returns still shows as read before: settle it before comparing.
        status_json_for(&c, &StatusOptions::default());
        let options = |repos: &[&str], base: Option<&str>, open: bool, brief: bool| StatusOptions {
            all: false,
            open,
            brief,
            repos: repos.iter().map(|r| r.to_string()).collect(),
            base: base.map(str::to_string),
        };
        let cases: [(&[&str], Option<&str>, &[&str]); 5] = [
            (&[], None, &["alpha#1", "alpha#2", "beta#3"]),
            (&["beta"], None, &["beta#3"]),
            (&[], Some("main"), &["alpha#1", "beta#3"]),
            (&["alpha"], Some("main"), &["alpha#1"]),
            (&["alpha"], Some("release/9.9"), &[]),
        ];
        for (repos, base, expected) in cases {
            for brief in [false, true] {
                for open in [false, true] {
                    let asked = options(repos, base, open, brief);
                    let mut tool = status_json_for(&c, &asked);
                    let what = format!("{asked:?}");
                    assert_eq!(tickets(&tool), expected, "{what}");
                    // The merged alpha#7 is counted when its repo and base are in scope.
                    let in_scope =
                        repos.iter().all(|r| *r == "alpha") && base.is_none_or(|b| b == "main");
                    assert_eq!(tool["finished_hidden"], usize::from(in_scope), "{what}");
                    tool.as_object_mut().unwrap().remove("finished_hidden");
                    assert_eq!(tool, cli_status_json(&c, &asked), "{what}");
                    if brief {
                        assert!(tool["items"][0].get("title").is_none(), "{what}");
                    }
                }
            }
        }
    }

    #[test]
    fn the_status_tool_refuses_all_with_open_or_brief_and_an_unknown_repo() {
        let (_f, c) = two_repos_queued();
        for flag in ["open", "brief"] {
            let mut asked = args(json!({"all": true}));
            asked.insert(flag.to_string(), Value::Bool(true));
            let refused = tool_queue_status(&c, &asked);
            assert!(err_text(&refused).contains("all"), "{flag}");
        }
        let unknown = tool_queue_status(&c, &args(json!({"repo": ["alpha", "nope"]})));
        assert!(err_text(&unknown).contains("nope"));
        // A repo can be given as a comma-separated string too.
        let both = tool_queue_status(&c, &args(json!({"repo": "alpha,beta", "brief": true})));
        let both: Value = serde_json::from_str(&text(&both)).unwrap();
        assert_eq!(tickets(&both), ["alpha#1", "alpha#2", "beta#3"]);
    }

    /// [`two_repos_queued`] with alpha's main (it has items), alpha's release/0.9 (nothing to do)
    /// and beta's release/2.0 (held, with no item) on record.
    fn two_repos_with_bases() -> (TestDb, Conductor) {
        let (file, c) = two_repos_queued();
        queue::seed_passed_base(&c.conn, "r1", "main", |_| {});
        queue::seed_passed_base(&c.conn, "r1", "release/0.9", |_| {});
        queue::seed_passed_base(&c.conn, "r2", "release/2.0", |s| {
            s.held_at = Some("2026-06-01T12:00:00Z".into())
        });
        (file, c)
    }

    #[test]
    fn the_status_without_all_lists_only_the_current_bases() {
        let (_f, c) = two_repos_with_bases();
        for brief in [false, true] {
            let options = StatusOptions {
                brief,
                ..Default::default()
            };
            let json = status_json_for(&c, &options);
            assert_eq!(
                queue::suite_bases(&json).unwrap(),
                ["alpha main", "beta release/2.0"],
                "brief {brief}"
            );
            // The same as `queue status --open --json` (and `--brief`).
            assert_eq!(
                json["branch_suites"],
                cli_status_json(&c, &options)["branch_suites"]
            );
        }
    }

    #[test]
    fn the_status_without_all_has_no_branch_suites_key_when_no_base_is_current() {
        let (_f, c) = seeded();
        queue::seed_passed_base(&c.conn, "r1", "release/0.9", |_| {});
        let json = status_json(&c, false);
        assert!(json.get("branch_suites").is_none(), "{json}");
        assert_eq!(
            queue::suite_bases(&status_json(&c, true)).unwrap(),
            ["alpha release/0.9"]
        );
    }

    #[test]
    fn the_status_with_all_lists_every_base_with_the_same_fields() {
        let (_f, c) = two_repos_with_bases();
        let json = status_json(&c, true);
        assert_eq!(
            queue::suite_bases(&json).unwrap(),
            ["alpha main", "alpha release/0.9", "beta release/2.0"]
        );
        assert_eq!(
            json["branch_suites"],
            serde_json::to_value(queue::branch_suites::status_rows(&c.conn).unwrap()).unwrap()
        );
    }

    #[test]
    fn repo_and_base_narrow_the_status_bases_with_and_without_all() {
        let (_f, c) = two_repos_with_bases();
        let bases = |all: bool, repo: Option<&str>, base: Option<&str>| {
            let options = StatusOptions {
                all,
                repos: repo.map(|r| vec![r.to_string()]).unwrap_or_default(),
                base: base.map(str::to_string),
                ..Default::default()
            };
            queue::suite_bases(&status_json_for(&c, &options))
        };
        assert_eq!(bases(false, Some("alpha"), None).unwrap(), ["alpha main"]);
        assert_eq!(
            bases(true, Some("alpha"), None).unwrap(),
            ["alpha main", "alpha release/0.9"]
        );
        assert_eq!(
            bases(false, None, Some("release/2.0")).unwrap(),
            ["beta release/2.0"]
        );
        assert_eq!(bases(false, None, Some("release/0.9")), None);
        assert_eq!(
            bases(true, None, Some("release/0.9")).unwrap(),
            ["alpha release/0.9"]
        );
    }
}
