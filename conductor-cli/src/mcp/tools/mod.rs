use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use conductor_core::Conductor;
use rmcp::model::{CallToolResult, Tool, ToolAnnotations};
use serde_json::{json, Value};

use crate::mcp::helpers::{check_unknown_args, schema, schema_typed, tool_err};

mod agents;
mod gates;
mod issues;
mod needs_you;
mod pipeline;
mod plan;
mod prs;
mod queue;
mod repos;
mod runs;
mod tickets;
mod workflows;
mod worktrees;

#[cfg(test)]
pub(crate) mod test_helpers;

/// Tools that only read the database. The server bounds these with a timeout;
/// every tool in `conductor_tools()` must appear in exactly one of this list and
/// `OTHER_TOOLS` (enforced by a test), so a new tool cannot go unclassified.
pub(super) const READ_ONLY_TOOLS: &[&str] = &[
    "conductor_list_runs",
    "conductor_list_agent_runs",
    "conductor_get_step_log",
    "conductor_run_stats",
    "conductor_usage",
    "conductor_needs_you",
    // Reads the stored milestones; writes only a sync request, and never asks GitHub.
    "conductor_plan",
    "conductor_queue_pool_list",
    "conductor_queue_milestone_report",
    "conductor_queue_recap",
    "conductor_get_review",
    "conductor_list_worktrees",
    "conductor_list_tickets",
    "conductor_get_ready_tickets",
    "conductor_list_repos",
    "conductor_list_workflows",
    "conductor_list_templates",
];

/// The description of the `server` argument of the tools that read another machine: the rules
/// every one shares, then the `extra` sentences of that tool.
fn server_arg_description(extra: &str) -> String {
    format!(
        "Ask another machine's conductor server instead, by its name in `conductor server \
         remote list`; only a person adds one.{extra} An error starts with `remote_unavailable` \
         when it didn't answer, or with `remote_key_refused`"
    )
}

/// Tools that mutate state, run workflows, or shell out to the network. Timing
/// these out would report failure for work that is still in progress.
#[cfg(test)]
const OTHER_TOOLS: &[&str] = &[
    // Never asks GitHub, but for a parked merge item it runs git in the item's worktree (#4766):
    // no database-only timeout fits it.
    "conductor_queue_show",
    "conductor_create_worktree",
    "conductor_delete_worktree",
    "conductor_sync_tickets",
    "conductor_run_workflow",
    "conductor_approve_gate",
    "conductor_reject_gate",
    "conductor_adopt_worktree",
    "conductor_push_worktree",
    // Shells out to tmux, and sleeps briefly to confirm claude started.
    "conductor_open_session",
    // Same tmux launch as `conductor_open_session`.
    "conductor_take_over_session",
    "conductor_set_base_branch",
    "conductor_cancel_run",
    // Writes the run's pause request, and gives a run no engine holds its pause at once.
    "conductor_pause_run",
    "conductor_dismiss_run",
    // Blocks by design until the run finishes or times out, so it must not get the read timeout.
    "conductor_wait_run",
    "conductor_resume_run",
    "conductor_list_prs",
    // Reads the DB, but also fetches PR detail with a synchronous `gh` call.
    "conductor_get_worktree",
    // Reads the DB, but its stale-process warning spawns `<exe> --version` probes (up to 2s each).
    "conductor_get_run",
    "conductor_validate_workflow",
    // Validates like `conductor_validate_workflow`, and may fetch the pinned base.
    "conductor_workflow_diagram",
    "conductor_register_repo",
    "conductor_unregister_repo",
    // Shells out to git (`rev-parse`, `worktree repair`) when paths change.
    "conductor_update_repo",
    "conductor_delete_ticket",
    "conductor_upsert_ticket",
    "conductor_instantiate_template",
    "conductor_create_gh_issue",
    // Asks `gh` whether each blocker's PR merged, and writes the pending/ready state.
    "conductor_queue_status",
    // Blocks by design like `conductor_wait_run`, so it must not get the read timeout.
    "conductor_queue_wait",
    // Writes queue items; a milestone add lists the milestone with `gh`.
    "conductor_queue_add",
    "conductor_queue_remove",
    "conductor_queue_clear",
    // Writes queue positions.
    "conductor_queue_move",
    // Writes the sign-off; reads the repo's verify-and-merge definition from disk.
    "conductor_queue_approve",
    // Writes the retry; a --from-step retry reads the failed run's steps.
    "conductor_queue_retry",
    // Makes a check due.
    "conductor_queue_recheck",
    // Posts a comment and reads the issue with `gh`, then makes a check due.
    "conductor_queue_answer",
    // Writes the being-fixed mark.
    "conductor_queue_fixing",
    // `run` does git work in the base's worktree and starts a run; `accept` asks origin.
    "conductor_queue_branch_suites",
    // Writes the merge hold.
    "conductor_queue_hold",
    // Starts the detached queue runner (waits up to 10 s for an old one to exit and 10 s for the
    // new one to claim the queue).
    "conductor_queue_run",
    "conductor_queue_stop",
    // Writes or deletes the stored queue pause.
    "conductor_queue_pause",
    "conductor_queue_resume",
    // Writes or clears a pool's live size.
    "conductor_queue_pool_set",
    "conductor_queue_pool_reset",
    // Writes or deletes which pool a workflow's runs use.
    "conductor_queue_pool_assign",
    "conductor_queue_pool_unassign",
    // Shells out to git, and may clone or fetch conductor-ai over the network.
    "conductor_pipeline_drift",
    // Creates a worktree, runs validate and the smokes as subprocesses, pushes and opens a PR.
    "conductor_pipeline_bump",
];

/// Tools that block and report progress while they do.
pub(super) fn reports_progress(name: &str) -> bool {
    matches!(name, "conductor_wait_run" | "conductor_queue_wait")
}

pub(super) fn is_read_only(name: &str) -> bool {
    READ_ONLY_TOOLS.contains(&name)
}

/// Every tool's schema rejects undeclared top-level arguments, so validating clients refuse
/// the call before sending it. Nested maps (such as `inputs`) keep their own settings.
/// Input schema of a gate answer: the run or ticket holding the gate, its step and a feedback
/// text described by `feedback`.
fn gate_schema(feedback: &str) -> Arc<serde_json::Map<String, Value>> {
    schema(&[
        ("run_id", crate::commands::GATE_RUN_ID_HELP, false),
        ("ticket", crate::commands::GATE_TICKET_HELP, false),
        (
            "step_id",
            "Step ID of the gate to answer, from conductor_wait_run, conductor_get_run or the \
             queue tools' waiting_gate",
            true,
        ),
        ("feedback", feedback, false),
    ])
}

pub(super) fn conductor_tools() -> Vec<Tool> {
    let mut tools = all_tools();
    for tool in &mut tools {
        let mut map = (*tool.input_schema).clone();
        map.entry("additionalProperties")
            .or_insert(Value::Bool(false));
        tool.input_schema = Arc::new(map);
    }
    tools
}

/// Tool name -> sorted names of its schema properties.
fn tool_arg_names() -> &'static HashMap<String, Vec<String>> {
    static NAMES: OnceLock<HashMap<String, Vec<String>>> = OnceLock::new();
    NAMES.get_or_init(|| {
        conductor_tools()
            .into_iter()
            .map(|t| {
                let mut names: Vec<String> = t
                    .input_schema
                    .get("properties")
                    .and_then(Value::as_object)
                    .map(|p| p.keys().cloned().collect())
                    .unwrap_or_default();
                names.sort();
                (t.name.to_string(), names)
            })
            .collect()
    })
}

fn all_tools() -> Vec<Tool> {
    vec![
        Tool::new(
            "conductor_list_tickets",
            "List tickets for a repo. Filters: label, search, include_closed. \
             Individual tickets with full body available at `conductor://ticket/{repo}/{id}`.",
            schema_typed(&[
                ("repo", "string", "Repo slug (e.g. my-repo)", true),
                (
                    "label",
                    "string_list",
                    "Filter by label name (array of strings or comma-separated, e.g. 'bug,enhancement')",
                    false,
                ),
                (
                    "search",
                    "string",
                    "Text search against ticket title and body",
                    false,
                ),
                (
                    "include_closed",
                    "string",
                    "Set to 'true' to include closed tickets (default: open only)",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_list_worktrees",
            "List worktrees for a repo. Defaults to active worktrees only; pass status=all to include merged/abandoned. \
             Individual worktrees available in detail via the `conductor://worktree/{repo}/{slug}` resource. \
             Supports pagination via limit (default 50) and offset (default 0).",
            schema(&[
                ("repo", "Repo slug", true),
                ("status", "Filter by status: 'active' (default) or 'all'", false),
                ("limit", "Max worktrees to return (default 50)", false),
                (
                    "offset",
                    "Number of worktrees to skip for pagination (default 0)",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_create_worktree",
            "Create a new worktree (git branch + working directory) for a repo.",
            schema(&[
                ("repo", "Repo slug", true),
                (
                    "name",
                    "Worktree name, without '/' (e.g. feat-my-feature or fix-bug-123)",
                    true,
                ),
                (
                    "ticket_id",
                    "Ticket to link (optional): an issue number ('680' or '#680'), Jira key or ticket ULID of a ticket in this repo. An unknown ticket fails before any git change; sync tickets first for a new issue.",
                    false,
                ),
                (
                    "from_branch",
                    "Branch to fork from at create time (optional). Defaults to the repo default branch.",
                    false,
                ),
                (
                    "force",
                    "Set to 'true' to create the worktree even if the primary checkout has uncommitted changes (default: false). The checkout is left untouched (not fast-forwarded) and the worktree branches from origin/<base>. Ask the user before using it.",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_adopt_worktree",
            "Register an existing on-disk git worktree into conductor without recreating it. \
             Validates the path is a real git worktree of the repo, derives branch and slug from \
             on-disk state, and inserts the worktrees row. Refuses if a row already exists for \
             the same slug.",
            schema(&[
                ("repo", "Repo slug", true),
                ("path", "Absolute path to the existing worktree directory", true),
                (
                    "branch",
                    "Branch name override (auto-detected from `git branch --show-current` if omitted)",
                    false,
                ),
                (
                    "base_branch",
                    "Base branch to record (defaults to repo default branch)",
                    false,
                ),
                (
                    "ticket_id",
                    "Ticket to link (optional): an issue number ('680' or '#680'), Jira key or ticket ULID of a ticket in this repo. An unknown ticket fails before any git change; sync tickets first for a new issue.",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_set_base_branch",
            "Set the recorded base branch for a worktree. Validates that the new base is an ancestor of the worktree HEAD. \
             Pass rebase=true to rebase the branch onto the new base (blocked if the worktree has uncommitted changes). \
             Omit base_branch to reset to the repo default branch (no git validation).",
            schema(&[
                ("repo", "Repo slug", true),
                ("name", "Worktree slug", true),
                (
                    "base_branch",
                    "New base branch to record. Omit to reset to the repo default branch.",
                    false,
                ),
                (
                    "rebase",
                    "Set to 'true' to rebase the worktree branch onto the new base (default: false — rejects on mismatch)",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_delete_worktree",
            "Delete a worktree (destructive — removes the local git branch and working directory; \
             the branch on GitHub stays). Refuses a worktree in use (a run in it that hasn't \
             ended, or a queue item that isn't finished has it), one merged or abandoned already, \
             and one with uncommitted files or commits on no remote. Then show the person what \
             would be lost, and set discard_work only after they agreed.",
            schema_typed(&[
                ("repo", "string", "Repo slug", true),
                ("slug", "string", "Worktree slug to delete", true),
                (
                    "discard_work",
                    "boolean",
                    "Delete it also when its uncommitted files and unpushed commits are lost. \
                     Set it only after the person saw what would be lost and agreed (default false)",
                    false,
                ),
            ]),
        )
        .with_annotations(ToolAnnotations::new().destructive(true).read_only(false)),
        Tool::new(
            "conductor_sync_tickets",
            "Sync tickets from the configured issue source (GitHub/Jira) for a repo. \
             When ticket_id is provided, re-fetches only that one ticket without closing others. \
             A full sync also asks the API server to sync the repo's milestones when it is on GitHub.",
            schema(&[
                ("repo", "Repo slug", true),
                (
                    "ticket_id",
                    "Optional: ULID, external source ID (e.g. GitHub issue number or Jira key), \
                     or GitHub PR URL. When provided, re-fetches only this ticket.",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_run_workflow",
            "Start a workflow. Returns run_id immediately; block on it with conductor_wait_run. \
             The run executes in its own process on the installed conductor, so it survives an MCP restart. \
             Provide worktree or pr to target a specific context. \
             Use pr (PR number or URL) as a shortcut — it resolves the linked worktree automatically. \
             Refused with an error naming the usage estimate, the run's projected cost and resets_at \
             when it would not fit in the 5-hour or 7-day usage window; pass force: true to start it anyway.",
            {
                let mut props = serde_json::Map::new();
                props.insert(
                    "workflow".into(),
                    json!({ "type": "string", "description": "Workflow name" }),
                );
                props.insert(
                    "repo".into(),
                    json!({ "type": "string", "description": "Repo slug" }),
                );
                props.insert(
                    "worktree".into(),
                    json!({ "type": "string", "description": "Worktree slug, branch name or path (optional)" }),
                );
                props.insert(
                    "pr".into(),
                    json!({ "type": "string", "description": "PR number or URL to target. Resolves the linked worktree automatically. Mutually exclusive with `worktree`." }),
                );
                props.insert(
                    "inputs".into(),
                    json!({
                        "type": "object",
                        "additionalProperties": { "type": "string" },
                        "description": "Input key=value pairs (optional). Recognized keys: \
                            `ticket_id` — accepts either the internal ULID or the external source ID \
                            (e.g. GitHub issue number '382'); required for ticket-targeted workflows \
                            that use {{ticket_url}} or other {{ticket_*}} template variables. \
                            `pr_number` — PR number when targeting a pull request context."
                    }),
                );
                props.insert(
                    "dry_run".into(),
                    json!({
                        "type": "boolean",
                        "description": "If true, run in dry-run mode: gates are auto-approved, committing agents are prefixed with 'DO NOT commit or push', and the {{dry_run}} template variable is set to \"true\". No code is pushed and no GitHub side effects occur."
                    }),
                );
                props.insert("force".into(), force_property());
                let mut s = serde_json::Map::new();
                s.insert("type".into(), Value::String("object".into()));
                s.insert("properties".into(), Value::Object(props));
                s.insert(
                    "required".into(),
                    Value::Array(vec![
                        Value::String("workflow".into()),
                        Value::String("repo".into()),
                    ]),
                );
                Arc::new(s)
            },
        ),
        Tool::new(
            "conductor_list_runs",
            "List recent workflow runs, optionally filtered by repo, worktree, and/or status. \
             When repo is omitted, runs across all registered repos are returned and each row \
             includes a repo field. Supports pagination via limit (default 50) and offset (default 0). \
             By default, runs on worktrees that are no longer active (merged or abandoned) are omitted; \
             pass include_inactive=true to include them (repo-level runs with no worktree are always included). \
             Each row also shows, when known: ended_at, worktree_slug and worktree_branch, child: true with \
             parent_run_id for child runs, the ticket (source id), the pr number and the target label. \
             An `active_step` line names each running or waiting step with its pool, and the progress a \
             script step reports. \
             Pass top_level_only=true to hide child runs. \
             Dry runs (`conductor workflow validate --dry-run` smokes and runs started with dry_run) and their \
             child runs are hidden unless include_dry_run=true; each dry-run row shows dry_run: true. \
             Runs dismissed with conductor_dismiss_run stay in and show dismissed: true, unless \
             exclude_dismissed=true leaves them out. \
             For full step detail and conversation log on a specific run, read the `conductor://run/{run_id}` resource.",
            schema_typed(&[
                (
                    "repo",
                    "string",
                    "Repo slug (optional; omit to list runs across all repos)",
                    false,
                ),
                (
                    "worktree",
                    "string",
                    "Worktree slug, branch name or path to filter by (optional)",
                    false,
                ),
                (
                    "status",
                    "string",
                    "Filter by run status: pending, running, completed, failed, cancelled, waiting, stopped (optional)",
                    false,
                ),
                ("limit", "string", "Max runs to return (default 50)", false),
                (
                    "offset",
                    "string",
                    "Number of runs to skip for pagination (default 0)",
                    false,
                ),
                (
                    "include_inactive",
                    "boolean",
                    "Include runs on merged or abandoned worktrees (default false)",
                    false,
                ),
                (
                    "top_level_only",
                    "boolean",
                    "Hide child runs (runs started by another workflow run) (default false)",
                    false,
                ),
                (
                    "include_dry_run",
                    "boolean",
                    "Include dry-run runs (validate --dry-run smokes and runs started with dry_run) and their child runs (default false)",
                    false,
                ),
                (
                    "exclude_dismissed",
                    "boolean",
                    "Leave out runs dismissed with conductor_dismiss_run (default false)",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_list_agent_runs",
            "List agent runs with optional filters for repo, worktree, and/or status. \
             Use status=waiting_for_feedback for a Claude session waiting for a permission, \
             answered in the session. \
             Use status=idle for interactive sessions between turns (alive, awaiting the developer). \
             When repo is omitted, runs across all repos are returned. \
             Supports pagination via limit (default 50) and offset (default 0). \
             Agent runs that drive a dry-run workflow run (`validate --dry-run` smokes) are hidden \
             unless include_dry_run=true.",
            schema_typed(&[
                (
                    "repo",
                    "string",
                    "Repo slug (optional; omit to list runs across all repos)",
                    false,
                ),
                (
                    "worktree",
                    "string",
                    "Worktree slug, branch name or path to filter by (optional; requires repo)",
                    false,
                ),
                (
                    "status",
                    "string",
                    "Filter by run status: running, waiting_for_feedback, idle, completed, failed, cancelled (optional)",
                    false,
                ),
                ("limit", "string", "Max runs to return (default 50)", false),
                (
                    "offset",
                    "string",
                    "Number of runs to skip for pagination (default 0)",
                    false,
                ),
                (
                    "include_dry_run",
                    "boolean",
                    "Include agent runs that drive dry-run workflow runs (validate --dry-run smokes) (default false)",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_get_run",
            "Get the status and step details of a workflow run. \
             A running agent step also shows the command it is running and for how long, its \
             latest text update, the elapsed time with the share spent in commands, and, when the \
             agent echoes `[PROGRESS]` lines, a provisional count. A running script step that reports \
             progress shows it, with the time of its last output, and one that says it waits \
             shows what for (`waits for you: <message>` or `waits quietly for <what>`). \
             A stopped run shows its stop_reason, or `refused: <reason>` for a run a recipe \
             refused on purpose, which can't be resumed. \
             For richer detail including the conversation log tail (last 20 messages from \
             the Claude Code session), read the `conductor://run/{run_id}` resource — \
             this context is not available from this tool. \
             Appends a warning when any running conductor process predates its installed binary.",
            schema(&[("run_id", "Workflow run ID", true)]),
        ),
        Tool::new(
            "conductor_get_review",
            "A review-pr run's review as structured data: the review-aggregator output \
             (blocking_findings, answered_findings, off_diff_findings, overall_approved, summary, \
             reviewed_by), the run status, the scope reviewed (full, or incremental since a sha), \
             the reviewers that ran or were skipped, and the posted GitHub review (url, id, event, overall_approved). \
             Gate on the top-level `approved`, not review.overall_approved: the submit-review \
             step can override the aggregator, and a note says so. \
             Read-only, DB only. Pass run_id (a review-pr run, or a parent ticket-to-pr or \
             iterate-pr run, which resolves to its latest review) or repo + pr to get the latest \
             review-pr run for that PR.",
            schema_typed(&[
                (
                    "run_id",
                    "string",
                    "review-pr run ID, or a parent run ID (resolves to its latest review-pr run)",
                    false,
                ),
                (
                    "repo",
                    "string",
                    "Repo slug; use with pr instead of run_id",
                    false,
                ),
                ("pr", "integer", "PR number (requires repo)", false),
            ]),
        ),
        Tool::new(
            "conductor_run_stats",
            "Time, review cycles, tokens and cost for a workflow run and its child runs: wall \
             time per step and per review round (one cycle per round), blocking findings by reviewer, triage and verify \
             outcomes, and tokens, cache, cost and turns summed from agent runs. Read-only. \
             Pass several comma-separated run ids to combine them (e.g. a ticket-to-pr run and \
             its follow-up iterate-pr run); set compare_run_id to compare against another run.",
            schema_typed(&[
                (
                    "run_id",
                    "string_list",
                    "Workflow run ID; an array or comma-separated IDs are combined into one report",
                    true,
                ),
                (
                    "compare_run_id",
                    "string_list",
                    "Run ID(s) to compare against (array of strings or comma-separated)",
                    false,
                ),
                (
                    "json",
                    "boolean",
                    "Return JSON instead of the text report",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_wait_run",
            "Block until a workflow run (and its child runs) reaches a terminal status, it \
             shows no lease or step activity for stall_after_secs (stalled), or timeout_secs passes. Returns the outcome \
             (completed|failed|stopped|cancelled|timeout|stalled|gate_waiting; stopped is a run that ended on purpose, with stop_reason: its status is stopped, or failed for a legacy conductor-stop: refusal or a rejected gate), error, and the last step with its \
             context. gate_waiting means a step in the run or a child run waits at a gate for a person: \
             the result lists each gate's run_id, step, step ID, type, prompt, timeout, options and plan path. \
             Approve it (conductor_approve_gate with the gate's run_id and step_id), then call again. Pass \
             through_gates to keep waiting instead. Prefer this over polling conductor_get_run. Timeout and stalled do not mean the run ended: call conductor_wait_run again, or check \
             conductor_list_runs / `conductor workflow active`, before resuming or starting conflicting work. \
             A stalled result includes stall_reason, the lease age and the newest step activity. \
             A finished review-pr run, or the newest review-pr run below the run once it has finished, adds a `review:` line and a \
             `review_json:` line with the object `workflow wait --json` gives: run_id, pr_number, commit, approved, event \
             (APPROVE, COMMENT or REQUEST_CHANGES; null when nothing was posted) and the blocking findings (file, line, reviewer, text); \
             the outcome is still completed when the review asks for changes. Without a progress token the wait is \
             capped at 1500s so clients that abort silent calls after 30 minutes don't cut it off.",
            Arc::new({
                let mut m = serde_json::Map::new();
                m.insert("type".into(), json!("object"));
                m.insert("properties".into(), json!({
                    "run_id": { "type": "string", "description": "Workflow run ID" },
                    "timeout_secs": {
                        "type": "integer",
                        "description": format!(
                            "Give up after this many seconds (default {}, max {} when the client sends a progress token, \
                             otherwise capped at {}). On outcome: timeout, call again.",
                            runs::WAIT_DEFAULT_TIMEOUT_SECS,
                            runs::WAIT_MAX_TIMEOUT_SECS,
                            runs::WAIT_MAX_TIMEOUT_NO_PROGRESS_SECS
                        )
                    },
                    "through_gates": {
                        "type": "boolean",
                        "description": "Keep waiting through human gates instead of returning gate_waiting (default false)"
                    },
                    "stall_after_secs": {
                        "type": "integer",
                        "description": format!(
                            "Report a stall when a non-terminal run shows no lease or step activity for this many seconds (default {})",
                            conductor_core::workflow::WaitOptions::default().stall_after.as_secs()
                        )
                    }
                }));
                m.insert("required".into(), json!(["run_id"]));
                m
            }),
        ),
        Tool::new(
            "conductor_approve_gate",
            "Approve a waiting gate in a workflow run, named by its step_id. For the gate of a \
             queue item give `ticket`: the run that holds the gate is looked up among the item's \
             ticket run, prepare run and merge run and their child runs. For a run outside the \
             queue give `run_id`. Give exactly one of the two. The answer is refused and changes \
             nothing without a step_id, or when that gate was already answered or isn't waiting; \
             the error says by whom and which gates are waiting now. Read a newly \
             waiting gate before answering it. \
             When the gate has multi-select options, pass the chosen values as `selections`. \
             An empty selections array means 'approve with nothing selected' (skip). \
             The run continues on its own once the gate is approved; don't call \
             conductor_resume_run unless the run's process has died. When the run belongs to a \
             queue item and no `[queue] max_concurrent` slot is free, the reply says it is \
             waiting for one: the answer is recorded, and the run continues when its turn in the \
             queue order comes, as long as the queue runner is running.",
            {
                let mut m = (*gate_schema("Optional feedback or approval message")).clone();
                if let Some(Value::Object(props)) = m.get_mut("properties") {
                    props.insert(
                        "selections".into(),
                        json!({
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Optional list of selected option values for multi-select gates"
                        }),
                    );
                }
                Arc::new(m)
            },
        ),
        Tool::new(
            "conductor_reject_gate",
            "Reject a waiting gate in a workflow run, named by its step_id; refused like an \
             approval when that gate isn't waiting. As for an approval, give `ticket` for the \
             gate of a queue item or `run_id` for a run outside the queue, exactly one of the \
             two. Like an approval, the answer is recorded \
             straight away, and the reply says so when a queue item's run has to wait for a free \
             slot before it acts on it, which takes a running queue runner.",
            gate_schema("Optional feedback or rejection reason"),
        ),
        Tool::new(
            "conductor_push_worktree",
            "Push the current branch of a worktree to the remote.",
            schema(&[("repo", "Repo slug", true), ("slug", "Worktree slug", true)]),
        ),
        Tool::new(
            "conductor_open_session",
            "Open, resume or locate the interactive Claude Code session of a worktree, or of \
             the repo's main checkout when `slug` is omitted, in tmux. \
             If a session is already live, returns where it is; otherwise resumes the newest \
             past session, or starts a fresh one (`new`), which Claude's session lists show \
             under the worktree slug, or the repo slug for the main checkout. Never \
             switches the user's tmux focus: it returns the attach command instead.",
            schema_typed(&[
                ("repo", "string", "Repo slug", true),
                (
                    "slug",
                    "string",
                    "Worktree slug or branch. Omit to open the repo's main checkout, which \
                     gets no generated opener",
                    false,
                ),
                (
                    "new",
                    "boolean",
                    "Start a fresh session even when a past session exists",
                    false,
                ),
                (
                    "prompt",
                    "string",
                    "Start prompt; overrides any generated opener",
                    false,
                ),
                (
                    "window",
                    "string",
                    "tmux window name (default: ticket key, or the worktree slug; the repo slug \
                     for the main checkout)",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_take_over_session",
            "Take over a finished (completed/failed/cancelled) headless agent run's Claude \
             session interactively in tmux; records an interactive run linked to it. Never \
             switches the user's tmux focus; returns the attach command.",
            schema_typed(&[
                (
                    "run_id",
                    "string",
                    "Agent run ID to take over (must be completed, failed or cancelled)",
                    true,
                ),
                (
                    "window",
                    "string",
                    "tmux window name (default: ticket key, or the worktree slug)",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_cancel_run",
            "Cancel a workflow run that is pending, running, or waiting. \
             In-progress steps and child agent runs are best-effort cancelled before \
             the run is marked cancelled. A run that failed on a usage limit and is waiting \
             to resume (it has a resume time) can be cancelled too: its waiter is stopped. \
             Cancelling a run that is stuck cancelling ends it when no process runs it any more.",
            schema(&[("run_id", "Workflow run ID to cancel", true)]),
        ),
        Tool::new(
            "conductor_pause_run",
            "Pause a workflow run at its next step (#3911): the step that runs finishes first \
             (an agent step can take a while), then the run waits, paused, and its process ends. \
             A run that waits at a gate, for a pool place or for its engine pauses at once. The \
             pause is of the run's whole tree, kept on its root run. A gate it waits at can still \
             be answered, and the answer counts after the resume. A second pause keeps the \
             first. The reply names the step that finishes first, or the step the run goes on \
             with. A paused run is neither a failure nor a wait for a person: conductor_wait_run \
             keeps waiting through it, and its `wait` is `{kind: paused, by, reason, since, \
             step}`. conductor_resume_run takes the pause back before it took effect, or goes on \
             from that step on the installed conductor; a queue item's paused run is resumed by \
             the queue runner. Refused for a run that ended or is being cancelled. Same as \
             `conductor workflow pause`.",
            schema_typed(&[
                ("run_id", "string", "Workflow run ID to pause", true),
                ("reason", "string", "Why, shown with the pause", false),
                (
                    "by",
                    "string",
                    "Who pauses it, shown with the pause (default: the user conductor runs as)",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_dismiss_run",
            "Dismiss an ended workflow run (completed, failed, stopped, needs_resume or cancelled), \
             so run lists that leave out dismissed runs drop it. A pending, running, waiting or \
             cancelling run is refused. The run keeps its status and history. A dismissed run \
             can't be resumed until the dismissal is undone with undo=true. \
             conductor_list_runs with exclude_dismissed=true leaves it out.",
            schema_typed(&[
                ("run_id", "string", "Workflow run ID to dismiss", true),
                (
                    "undo",
                    "boolean",
                    "Clear the dismissal instead (default false)",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_list_workflows",
            "List available workflow definitions for a repo. Returns workflow names, descriptions, trigger types, targets, group, and input schemas (name, required, default, description for each input). \
             Full workflow definitions also available at `conductor://workflows/{repo}`.",
            schema(&[
                ("repo", "Repo slug (e.g. my-repo)", true),
                (
                    "worktree",
                    "Worktree slug or branch name (optional). When provided, lists workflows available in the worktree branch.",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_queue_status",
            "The machine-wide milestone queue: each item's state (pending, ready, running, \
             gated, approved, preparing, prepared, merging, merged, closed, handed_off, parked, \
             failed, cancelled; show a state you don't know as running), base branch, \
             workflow, run, PR and, for a waiting item, the blocking tickets it waits on \
             (any repo; for an item held as not ready, the ones it will wait for once started). \
             A `handed_off` item is finished with its PR open, not failed: a \
             `[[queue.finish_on_approve]]` rule leaves the merge to a person, `handed_off` gives \
             the rule's reason, and the items that wait on it wait until that PR merges. \
             Finished (merged, closed, handed_off and cancelled) items are left out by default and \
             counted in `finished_hidden`; `all: true` returns every item. \
             `running_step` is the step at work in the item's run, or null, with the `progress` a \
             script reports (`doing`, and maybe `done` of `total`) and its `last_output_at`; both \
             are for display only. Its `script_wait` is what the script says it waits for, or \
             null: a `person` wait has the `message` of what the person must do, a `quiet` one \
             what it waits for and maybe the `until` it expects. \
             `delayed_step` is a step of the item's run that takes longer than usual (`level` \
             `slow`) or also makes no progress (`stalled`: an agent, or a script whose reported \
             progress stands still), with the reason in `description`. \
             `stuck_signs`, left out when there is none, lists the signs that an agent step of \
             the item's runs is stuck (`sign` `no_change`: no change to its worktree in \
             [agents] stuck_no_change_turns turns), with the step and what was seen in \
             `detail`; a sign only warns. \
             `needs_person` is true when the item's run or merge waits at a gate a person has \
             to answer, it failed, it needs a sign-off, its run found it already fixed, or a \
             script of its run waits for a person (`running_step.script_wait`), and false \
             otherwise: an answered gate \
             (whose item keeps state `gated` while it waits for a slot), a gate conductor \
             decides itself (`pr_checks`, `quality_gate`) and an item waiting behind another. \
             Use it to decide whether to involve a person. \
             An `approved` item waits to prepare its PR; `preparing` runs `prepare-merge` \
             (`prepare_run_id`) off the merge lane, limited only by the agent and compute pools; \
             a person gate during it shows as `gated`; `prepared` waits for its turn in the \
             merge lane, then `merging` runs `merge-prepared` (`merge_run_id`). An item whose \
             base moved can go back from there to `approved` to be prepared again, with no person \
             asked: `send_backs` lists each time, oldest first (`at`, `kind`, `text`, `files`, \
             `checks`), and is absent when there was none. A repo whose \
             pipeline base has no `merge-prepared` goes from `approved` to `merging` with \
             verify-and-merge. \
             `waiting_gate` is set while a `gated` or `merging` item's run waits for a person at a \
             gate: the `run_id` that holds it and the `step_id` to answer (conductor_approve_gate \
             or conductor_reject_gate with the item's `ticket` and that `step_id`), \
             `step_name`, `gate_type`, `prompt` and `waiting_since`; \
             null otherwise. `waiting_for_slot` is set while the run of a `gated` or `merging` \
             item waits for a place: `pool` is `agent` for a free `max_concurrent` slot, or the \
             pool the repo's `[step_pools]` name; `step` is the step that waits; `answered_gate` is \
             the gate a person answered, null when no gate is involved (also `run_id`, \
             `step_name`, `answered_at`); null otherwise. `waiting_for_merge` names the approved, preparing, prepared or merging item a `ready` \
             one waits for, because both have the same repo and base, or the merge that a `merging` \
             item whose gate is answered lets go first, or, for an `approved` item, the item \
             ahead whose PR conflicts with its own: it prepares once that one has merged or is no \
             longer ahead (`repo`, `ticket`, `base_branch`, `state`, `pr_number`); null \
             otherwise. State `parked` covers five \
             things, with the reason in `parked_reason`, and a sixth: its check found the ticket \
             not ready (`check.state` `held`, the questions in `check.questions`): it needs a \
             person, who answers on the ticket (it is checked again once it changes), calls \
             conductor_queue_approve to start it anyway or conductor_queue_recheck to check it \
             again. A ticket found ready but edited while its check ran is held too, with \
             `check.settling_until` set to when the runner checks it again once its edits settle \
             (a further edit moves it): show it as settling; it needs no person (`needs_person` \
             false). `check` is the ticket's ready check (`state`: due, checking, passed, held, \
             failed, skipped or overridden; `note` says why a failed check didn't check it, and \
             the item then goes on unchecked; `settling_until` as above, else null); null when \
             the item isn't checked. An item whose \
             check is due or checking stays `pending`; other items start meanwhile. Its ticket \
             run found the ticket already fixed on the base (`already_fixed` set, with `run_id`, `base`, `fixed_by` and the \
             evidence `comment_url`): nothing failed, a person confirms it, and `retry.options` \
             offers `close_as_fixed` (recommended: closes the issue and finishes the item as \
             state `closed`, which counts as done for the items waiting on it) and `start_over`. Its PR is held for a person to merge (`parked_from` `merge` and \
             `parked_reason` starting `held for a person to merge: `, then the matching \
             `[[queue.hold_merge]]` rule's reason): nothing failed, so don't call it failed; show \
             it as held. It needs no action (`needs_person` false, `retry` null, `wait` names its \
             own PR's merge): it leaves the queue when its PR merges or closes, and the items \
             waiting on it wait for that merge. conductor_queue_retry and conductor_queue_approve \
             refuse it. The item failed (`parked_from` `run`, or `merge` without the hold \
             prefix): call it failed, and `retry.options` lists what conductor_queue_retry can \
             do, the recommended one first, each with `action` (`merge_again`, `resume`, \
             `start_over`, `close_as_fixed` or `use_finished_run`), `from_step` to pass on and \
             `description`. `use_finished_run` comes first for an item parked in its run whose own \
             run completed after the park, with its PR open: a retry takes it on from that run's \
             result. It needs a sign-off \
             (`sign_off` `needed`). Or it only waits on another item (`parked_from` \
             `dependency`), named in `parked_on`. A failed item that a person marked as being \
             fixed (conductor_queue_fixing) has `being_fixed` set (`note`, `since`, `until`): \
             show it as waiting with the note; it needs a person again once `until` passes. A \
             `pending` item with `waiting_after` set (`item_id`, `repo`, `ticket`, `state`, \
             `action`, `from_step`, `hold`) waits for that item to merge after \
             conductor_queue_retry with `after`, then the runner retries it; `state` is null once \
             that item left the queue. An item whose merge is held after another \
             (conductor_queue_hold) also has `waiting_after`, with `hold` true and `action` \
             `merge_again`: it keeps its state, its run goes on, and its merge starts once that \
             item merged. `needs_person` is false for all of these, and for a held item. `retry` is null for any item that didn't \
             fail or wasn't found already fixed. `run_status` is the status of a `running`, \
             `preparing`, `merging` or `gated` item's own run (its prepare-merge run while \
             preparing or gated during prepare, its merge run while merging), null \
             for other states. Only the queue runner changes `state`: a terminal `run_status` \
             (completed, failed, cancelled, stopped), or `running` on a `gated` item whose gate \
             was answered, means the runner hasn't recorded it yet (check `runner.running`). \
             `runner.pause` is the queue pause in force (`reason`, `since`, `until`, \
             `let_merges_finish`; conductor_queue_pause), null when the queue isn't paused: \
             nothing new starts, and an item it holds has `wait` `queue_paused`. An item whose \
             start the runner holds for another reason has `wait` `start_held`, with the `reason`. \
             `runner.pools_set_live` has each pool whose size was set live (`pool`, `capacity`, \
             `default_capacity`, the config's, and `until`; conductor_queue_pool_set), empty when \
             all have the config's. \
             `runner.pool_processes` has each command run with `conductor queue pool run` that has \
             a pool place or waits for one (`pool`, `label`, `has_place`, `since`). \
             `in_flight` is \
             true while an item is running, preparing or merging, a ticket check is running, or \
             an approved or prepared one can still merge; wait \
             for it to be false to know a paused queue has drained. \
             Refreshes pending/ready first, asking `gh` whether each blocker's PR \
             merged into its base. Same JSON as `conductor queue status --json`, which has \
             every item unless asked for less, and no `finished_hidden`. `repo` and `base` keep \
             only those repos' items and that base's (an unknown repo is an error, a base with no \
             items an empty list), and `in_flight` and `branch_suites` follow them. `brief: true` \
             returns `runner`, `watch_mode`, `in_flight`, `finished_hidden` and per unfinished \
             item only `ticket` (`<repo>#<n>`), `state` (as people read it: failed, sign-off, \
             waiting, not-ready, held, ...), `base_branch`, `pr`, `run_id`, `step`, `step_secs`, \
             `needs_person`, `reason` (one line, at most 120 characters) and `cost_usd`; use it \
             when you only need the states. Without `all`, `branch_suites` has only the current \
             bases: those with an unfinished queue item, a run of their suites going on or \
             starting again later (`run_id`, `retry_after`), or their merges held; the key is \
             left out when there is none. `all: true` returns every base on record.",
            schema_typed(&[
                (
                    "all",
                    "boolean",
                    "Return finished (merged, closed, handed_off and cancelled) items too, and \
                     every base on record in `branch_suites`, not only the current ones \
                     (default false); not with `open` or `brief`",
                    false,
                ),
                (
                    "repo",
                    "string_list",
                    "Only the items of these repos: slugs, as an array of strings or \
                     comma-separated (default: every repo)",
                    false,
                ),
                (
                    "base",
                    "string",
                    "Only the items with this base branch, such as release/1.2.0",
                    false,
                ),
                (
                    "open",
                    "boolean",
                    "Leave out the finished items, as the tool does by default (the CLI's \
                     `--open`)",
                    false,
                ),
                (
                    "brief",
                    "boolean",
                    "One short object per unfinished item instead of every field (default false)",
                    false,
                ),
                (
                    "server",
                    "string",
                    server_arg_description(
                        " The answer has the same form without `agent_may`, `agent_handling`, \
                         `branch_suites` and `finished_hidden`. That server sends only \
                         unfinished items, so `all` can't go with it, and `repo` is matched by \
                         name. Its queue can only be read from here",
                    )
                    .as_str(),
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_queue_wait",
            "Block until the milestone queue needs a person, an item costs more than `cost_cap`, \
             a step takes longer than usual, the runner holds new starts for the usage limit or \
             for disk space, nothing is left to run, or a release is ready to ship. Reads the \
             database, and writes only which slow and stalled steps, which usage and disk space \
             holds and which ready releases it has reported. Returns JSON with `outcome`: gate_waiting (an item's run or merge \
             waits at a gate for a person), parked (an item failed, needs a sign-off or isn't \
             ready, with `cause` `not_ready` for a ticket its check held; one that only waits on \
             another doesn't count), nothing_to_run, stalled (a step is past its usual time \
             and makes no progress: an agent, or a script that reported progress and then went \
             silent), slow (a step takes longer than usual for its repo), over_cost (with \
             `cost_cap`: a running, gated, preparing or merging item's runs and their child runs \
             have recorded more than the cap; the item's `cost_usd`, its `run_id` and the \
             `cost_cap` are in the JSON; nothing was stopped, and the next wait returns it again \
             until the item is retried, removed or the cap is raised), usage_hold (the runner \
             holds new starts until `usage_hold.resets_at`; nothing to do, and each reset time is \
             returned once, whoever waits), disk_hold (the runner starts nothing new because \
             `disk_hold.path` has `disk_hold.free_gb` GB free, below `disk_hold.min_free_gb` \
             ([queue] min_free_disk_gb); runs in flight go on, nothing to do if space frees \
             itself, and each hold is returned once, whoever waits), branch_suites_failed (the \
             device suites of [queue.branch_suites] failed twice on a base branch, listed in \
             `branch_suites` with the commit, the failing tests and the PRs merged since the last \
             good commit; the queue merges nothing more into it, and every wait returns it until \
             a person runs conductor_queue_branch_suites with action run or accept), stuck (an \
             agent step shows a sign of being stuck, such as no change to its worktree in \
             [agents] stuck_no_change_turns turns; the item's `stuck_sign` has the step and what \
             was seen; nothing was stopped, and each sign is returned once, whoever waits), \
             release_ready (every issue of a release the queue watches is closed and the release \
             hasn't shipped, by the runner's record of it; `releases` names it, with its \
             `waiting` tickets; each release is returned once per set of issues, whoever waits, \
             and again after an issue was added and closed; tell the owner, and never start the \
             release without their yes), script_waiting (a running script step waits for a \
             person, such as for a dialog on the machine; the item's `cause` is `script_wait` and \
             its `script_wait` has the `message`, the step and `since_at`; the item stays \
             `running`, and nothing in conductor answers it: tell the owner the message, and \
             never start the step again because of it; every wait returns it until the script \
             clears it or its step ends, and a new message is a new wait), \
             runner_gone \
             (items are left \
             but no runner is running: conductor_queue_run) or timeout (call again). A gate goes \
             first, then a failed item, then script_waiting, then over_cost, then a stalled or slow step, then stuck, \
             then usage_hold, then branch_suites_failed, then disk_hold, and release_ready last, \
             after nothing_to_run too: with nothing left to run the outcome is still \
             nothing_to_run. Every result has `releases`: the releases of its repos that are \
             ready to ship and haven't shipped, in the shape of conductor_queue_status's \
             `runner.releases`, empty when there is none. `items` names every item \
             behind the outcome with its `cause`, `parked_reason`, `parked_from`, `sign_off`, \
             `run_id` (the run to look at or answer), `waiting_gate` and `retry` (what a retry of \
             a failed item can do, the recommended option first). For a gate call \
             conductor_approve_gate or conductor_reject_gate with the item's `ticket` \
             (`<repo>#<n>`) and `waiting_gate`'s `step_id`; \
             for a stalled or slow one look at `delayed_step` (the step, its time so \
             far, its limit and why in `description`): nothing was stopped, and each slow step is \
             returned once, a stalled one again after `[queue] stall_repeat_minutes` (default 30) or after it made progress; for a \
             failed item \
             conductor_queue_retry, or conductor_queue_approve when `sign_off` is `needed`. An \
             item left failed or unsigned makes the next wait return at once. An item marked as \
             being fixed (conductor_queue_fixing) or waiting for another to merge \
             (conductor_queue_retry with `after`) needs no person: the wait doesn't return \
             `parked` for it until the mark runs out or the other item fails, and an item being \
             fixed keeps `nothing_to_run` from returning. Nor does it return for an item settling \
             after an edit during its check (`check.settling_until` set), which the runner \
             checks again by itself: it counts as left to run, and the wait returns `parked` \
             only if that re-check holds the ticket as not ready. Each item has `waiting_after`, \
             `being_fixed` and `run_status` as in conductor_queue_status. With the runner \
             stopped, an item whose run ended is still left to run and the wait returns \
             runner_gone: its terminal `run_status` shows the run ended. Pass `repo` to count only those \
             repos' items. Pass `exit_on` to end the wait only on some events, as \
             `--exit-on` does: e.g. [\"gate\",\"parked\",\"stalled\",\"done\"] waits through a \
             slow step without using up its report. Pass `ignore` with the tickets of items that \
             wait for their owner, as `--ignore` does: what each needs a person for now (its open \
             gate, failure, sign-off, ready-check hold or the wait of a script of its run) \
             doesn't end the wait, anything else it \
             needs later does. `items` lists the ignored ones that still wait with `ignored` \
             true, after those behind the outcome, and `nothing_to_ignore` names the ones that \
             needed nobody. Every result has a `cursor`: pass it as `since` to the next call, \
             as `--since` does, so that what it reported (the same gate, failure, ready-check \
             hold, script wait, item over the cap or held base branch) doesn't end that wait, while anything \
             that changed since ends it at once. Those items are listed after the new ones with \
             `seen` true and don't count as left to run; unlike `ignore`, they stay in your \
             hands. Prefer this over polling \
             conductor_queue_status. Same JSON as `conductor queue wait --json`.",
            schema_typed(&[
                (
                    "repo",
                    "string_list",
                    "Count only the items of these repos: slugs, as an array of strings or \
                     comma-separated (default: every repo)",
                    false,
                ),
                (
                    "timeout_secs",
                    "integer",
                    format!(
                        "Give up after this many seconds (default {}, max {} when the client sends \
                         a progress token, otherwise capped at {}). On outcome timeout, call again.",
                        runs::WAIT_DEFAULT_TIMEOUT_SECS,
                        runs::WAIT_MAX_TIMEOUT_SECS,
                        runs::WAIT_MAX_TIMEOUT_NO_PROGRESS_SECS
                    )
                    .as_str(),
                    false,
                ),
                (
                    "exit_on",
                    "string_list",
                    "End the wait only on these events: gate, parked, stalled, slow, done, \
                     runner-gone, over-cost, usage-hold, disk-hold, branch-suites-failed, stuck, \
                     release-ready, script-wait, as an \
                     array of strings or \
                     comma-separated (default: all of them). A timeout always ends the wait. \
                     Leaving out done can wait until the timeout once the queue is empty",
                    false,
                ),
                (
                    "cost_cap",
                    "number",
                    "Return over_cost when a running, gated, preparing or merging item's runs, \
                     with their child runs, have recorded more than this many US dollars (the \
                     sum `conductor workflow run-stats` reports); 0 or more. Default: no cap",
                    false,
                ),
                (
                    "ignore",
                    "string_list",
                    "Tickets whose present gate, failure, sign-off or ready-check hold doesn't end \
                     the wait: `<repo>#<n>`, a bare number, a ticket ULID or a queue item id, as \
                     an array of strings or comma-separated. A known ticket with no queue item \
                     is named in nothing_to_ignore; an unknown ticket, a bare number that \
                     matches no queue item or a ticket outside `repo` is an error",
                    false,
                ),
                (
                    "since",
                    "string",
                    "The `cursor` of an earlier result, passed back unread: what that result \
                     reported doesn't end this wait while it stays the same. One that can't be \
                     read is an error: call once without it. Empty counts as none",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_queue_add",
            "Queue a milestone's open tickets (milestone, in issue order) or the given tickets \
             (tickets: source ids, `#n` or ULIDs, in order) at the end of the queue, or as one \
             block directly before or after a queued ticket with `before` or `after` (refused, \
             adding nothing, when it isn't queued), or with `first: true` ahead of every ticket \
             not yet started (pending or ready; running, gated, approved, preparing, prepared and \
             merging items keep \
             their places). `last: true` makes the default end explicit. Give at most one of \
             `before`, `after`, `first` and `last`; more is refused, adding nothing. `placed` in \
             the result says where they went. Order matters only for items not yet started; a \
             ticket placed first still gets its ready check and waits on its blockers. Skips a \
             ticket already queued or with a PR already merged into the base, and (on a milestone \
             add) umbrella issues that other issues name in a `Part k/M of #U` header; a named \
             umbrella is refused unless `force` is true. A given ticket conductor doesn't know \
             yet syncs the repo's tickets first, once for all of them; one still unknown after \
             the sync is refused, adding nothing. By default the queue runner then checks \
             that each new ticket is ready (qualify-ticket-comment, one at a time, through the \
             usage check) before it starts that ticket; `checking` lists those tickets. A ticket \
             that isn't ready is held as not ready with its questions. `check: false`, or \
             `[repos.<slug>] queue_check = false` in the user config, turns the check off. \
             A milestone add targets the milestone's release branch (release/<milestone>) \
             when `base` is left out, and is refused, adding nothing, when that branch isn't on \
             origin; `base` set to the repo's default branch is refused while the release \
             branch exists unless `force_base` is true. Returns the items added, the tickets \
             skipped with reasons, `base_branch` and, when the add chose the base itself, \
             `base_note`. `held_by` lists the blockers of added tickets that aren't synced \
             tickets, with why each holds its ticket, and `blocker_warnings` the references that \
             are probably a typo and hold nothing. A `base` other than the default branch that \
             isn't on origin is refused, adding nothing, unless `after_release` is given. With \
             `after_release` (a release version, such as 0.30.0) the tickets wait for that \
             release to ship, on the base release/<milestone> (or `base`, which must be \
             release/<version>) even before it exists: they stay pending until the release's PR \
             into the default branch has merged and tag v<version> is on that branch, then the \
             runner creates and pushes the base from the default branch and they start. \
             With `before` or `after` too, the tickets go at that place, and that ticket must \
             be a queued ticket of the same repo and base, or the add is refused, adding \
             nothing.",
            schema_typed(&[
                ("repo", "string", "Repo slug (e.g. my-repo)", true),
                (
                    "milestone",
                    "string",
                    "GitHub milestone title; give this or tickets, not both",
                    false,
                ),
                (
                    "tickets",
                    "string_list",
                    "Tickets to queue (array of strings or comma-separated)",
                    false,
                ),
                (
                    "base",
                    "string",
                    "Branch the PRs target (default: with milestone, the milestone's release \
                     branch release/<milestone>, refused when it doesn't exist unless \
                     after_release is given; otherwise the repo's default branch). Refused when \
                     origin doesn't have it, unless after_release is given",
                    false,
                ),
                (
                    "workflow",
                    "string",
                    "Workflow to run for each item (default: ticket-to-pr)",
                    false,
                ),
                (
                    "force",
                    "boolean",
                    "Queue an explicitly named umbrella issue instead of refusing it",
                    false,
                ),
                (
                    "force_base",
                    "boolean",
                    "With milestone, allow base set to the repo's default branch when the \
                     milestone's release branch exists",
                    false,
                ),
                (
                    "check",
                    "boolean",
                    "Check that each ticket is ready before it starts (default true)",
                    false,
                ),
                (
                    "before",
                    "string",
                    "Put the new tickets, in order, directly before this queued ticket \
                     (`<repo>#<n>`, a bare number, a ticket ULID or a queue item id) instead of \
                     at the end; give at most one of before, after, first and last. With \
                     after_release it must be of the same repo and base",
                    false,
                ),
                (
                    "after",
                    "string",
                    "Put the new tickets, in order, directly after this queued ticket \
                     (`<repo>#<n>`, a bare number, a ticket ULID or a queue item id) instead of \
                     at the end; give at most one of before, after, first and last. With \
                     after_release it must be of the same repo and base",
                    false,
                ),
                (
                    "first",
                    "boolean",
                    "Put the new tickets, in order, ahead of every ticket not yet started \
                     (pending or ready); started items keep their places",
                    false,
                ),
                (
                    "last",
                    "boolean",
                    "Put the new tickets behind every item (the default; makes it explicit)",
                    false,
                ),
                (
                    "after_release",
                    "string",
                    "Wait for this release (X.Y.Z) to ship before the tickets start: its PR into \
                     the default branch merged and tag vX.Y.Z on that branch. The base \
                     (release/<milestone>, or base release/<version>) may not exist yet; the \
                     runner creates it then. With before or after, that ticket must be of \
                     the same repo and base",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_queue_remove",
            "Remove tickets from the queue. Each is `<repo>#<n>`, a bare number, a ticket ULID \
             or a queue item id. Refused while the item's run, gate, merge or ticket check is in \
             flight; an \
             item whose run has ended (cancelled, failed with no resume coming, completed, \
             stopped) can be removed even before the runner notices. A run whose engine died \
             hasn't ended: the runner resumes it.",
            schema_typed(&[(
                "tickets",
                "string_list",
                "Tickets to remove (array of strings or comma-separated)",
                true,
            )]),
        ),
        Tool::new(
            "conductor_queue_clear",
            "Remove every pending, ready, failed or waiting item (optionally only one repo's). \
             Items whose run, gate, merge or ticket check is in flight are kept and listed in \
             `in_flight`; an \
             item whose own run has ended is removed, as with `conductor_queue_remove`; \
             finished items are kept. Returns `removed`, `in_flight` and `dry_run`. Same as \
             `conductor queue clear --yes`.",
            schema_typed(&[
                (
                    "repo",
                    "string",
                    "Clear only this repo's items (slug) [default: every repo]",
                    false,
                ),
                (
                    "dry_run",
                    "boolean",
                    "List what would be removed and remove nothing",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_queue_move",
            "Move one or several queued tickets, as a block in the order given, directly before \
             or after another queued ticket, first (`first: true`: ahead of every ticket not yet \
             started, pending or ready, while running, gated, approved, preparing, prepared and \
             merging items keep \
             their places) or last (`last: true`: behind every item), and renumber the queue. \
             Each is `<repo>#<n>`, a bare number, a ticket ULID or a queue item id. Refused, \
             changing nothing, when a ticket isn't queued, when the anchor is one of the moved \
             tickets, and unless exactly one of `before`, `after`, `first` and `last` is given. \
             Order matters only for items not yet started: moving a running, \
             gated, preparing or merging item changes nothing until it is retried, and the \
             runner's ready \
             check still runs before any start. Same as `conductor queue move`.",
            schema_typed(&[
                (
                    "ticket",
                    "string_list",
                    "The tickets to move, as a block in the order given (array of strings or \
                     comma-separated)",
                    true,
                ),
                (
                    "before",
                    "string",
                    "Place them directly before this queued ticket; give exactly one of before, \
                     after, first and last",
                    false,
                ),
                (
                    "after",
                    "string",
                    "Place them directly after this queued ticket; give exactly one of before, \
                     after, first and last",
                    false,
                ),
                (
                    "first",
                    "boolean",
                    "Place them ahead of every ticket not yet started (pending or ready); \
                     running, gated, approved, preparing, prepared and merging items keep their \
                     places",
                    false,
                ),
                (
                    "last",
                    "boolean",
                    "Place them behind every item",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_queue_approve",
            "Sign off on a queue item whose PR's review was posted as a COMMENT \
             (state `parked`, `sign_off` `needed` in `conductor_queue_status`): the item goes \
             back to `approved`, and the queue runner reruns prepare-merge (verify-and-merge in a \
             repo without merge-prepared) on its PR with \
             the sign-off and squash-merges it. Only for a repo whose verify-and-merge is older \
             than pipeline base 0.31.0: a newer one asks for the sign-off at its `human_review` \
             gate, shown in `waiting_gate`, and conductor_approve_gate answers it. Refused for \
             any item not named here, including one held for a person to merge (its \
             `parked_reason` \
             starts `held for a person to merge: `), and when the \
             repo's verify-and-merge workflow has no `sign_off` input (update it from the \
             template). On an item its check held as not ready (`check.state` `held`), it \
             starts the item anyway instead, without checking it again: the item goes back to \
             `pending` and its check becomes `overridden`. On a `pending` item that waits only for \
             blockers that aren't synced tickets (`ticket_id` null in its `waiting_on`), it starts \
             the item without them and names them; a blocker added later holds it again. Refused, \
             with its name, when a blocker is a synced ticket. Same as `conductor queue approve`.",
            schema_typed(&[(
                "ticket",
                "string",
                "The ticket: `<repo>#<n>`, a bare number, a ticket ULID or a queue item id",
                true,
            )]),
        ),
        Tool::new(
            "conductor_queue_retry",
            "Retry a failed queue item (state `parked` in `conductor_queue_status`, whose `retry` \
             says what a retry can do and which `from_step` to use). A failed ticket run \
             (`parked_from` `run`) resumes from the recommended step (`retry.options[0]`), or \
             from `from_step`, keeping its finished steps, through the runner's usage check and \
             concurrency cap; with `action` `start_over` it starts over with a new run once its \
             blockers are done. A run that can't be resumed is refused with the reason, and \
             nothing changes: retry it with `action` `start_over`. An item that failed in verify-and-merge (`merge`) runs it again (`from_step` \
             doesn't apply). The items waiting behind it (`dependency`) return to pending and \
             become ready once it merges. An item whose run found it already fixed (`retry` offers \
             `close_as_fixed`) is closed with `action` `close_as_fixed`: its GitHub issue is \
             closed as completed with a link to the evidence, the item becomes `closed` and the \
             items waiting on it become ready; without an action it starts over. Refused for an \
             item that only waits on another (retry that one), for an item waiting for a sign-off \
             (`conductor_queue_approve`), for one held for a person to merge (its `parked_reason` \
             starts `held for a person to merge: `) and for one that didn't fail. A retry of an item being \
             fixed ends the mark. With `after` the retry waits for that queued ticket to merge \
             (or be closed as fixed): the item becomes `pending` with `waiting_after` set and \
             needs no person, and the runner then does the retry (a ticket run gets the new base \
             merged into its worktree first; verify-and-merge brings it in itself). If that \
             ticket fails, needs a sign-off, is found already fixed or leaves the queue, the item \
             is failed again with a reason naming it. `after` is refused for a ticket that isn't \
             queued, the item itself, one that can't merge before it (a cycle), one that needs a \
             person now (retry or mark it first) and with `close_as_fixed`. An item its check held \
             as not ready (`check.state` `held`) is checked again (`check_again`, the only action \
             it takes; `after` and `from_step` are refused); conductor_queue_recheck does the \
             same, also for a ticket whose check passed. An item whose merge stopped at the \
             `human_review` gate a person rejected with a note (`retry` offers `fix_from_note` \
             first) is fixed from that note with `action` `fix_from_note`: the merge runs again \
             and first has an agent make the change the note asks for; refused when the \
             rejection has no note, and with `after`. An item parked in its ticket run whose own \
             run completed after the park, with its PR open (`retry` offers `use_finished_run` \
             first), is taken on from that run's result with `action` `use_finished_run`, or \
             without an action: the queue reads the run's review and, approved or accepted, goes \
             on to preparing the merge, else parks it again; no new run starts. Refused with \
             `after`, and where it isn't offered. Same as `conductor queue retry`.",
            schema_typed(&[
                (
                    "ticket",
                    "string",
                    "The ticket: `<repo>#<n>`, a bare number, a ticket ULID or a queue item id",
                    true,
                ),
                (
                    "from_step",
                    "string",
                    "Resume the failed run from this step instead of the recommended one",
                    false,
                ),
                (
                    "action",
                    "string",
                    "What to do, from the item's `retry.options`: `close_as_fixed`, `start_over`, \
                     `resume` (with `from_step`, or the recommended step), `merge_again`, \
                     `fix_from_note`, `check_again` or `use_finished_run`. \
                     Without it: run the merge checks again for an item the merge lane parked, \
                     check again one its check held, start over one whose run found it already \
                     fixed, take on one whose run completed after its park (`use_finished_run`), \
                     else resume from `from_step` or the recommended step (refused when \
                     the run can't be resumed)",
                    false,
                ),
                (
                    "after",
                    "string",
                    "Wait for this queued ticket (`<repo>#<n>`, a bare number, a ticket ULID or a \
                     queue item id) to merge first, then do the retry. Refused when it already \
                     merged: leave it out",
                    false,
                ),
                (
                    "max_turns",
                    "integer",
                    "Give the agent step `from_step` names a limit of this many turns (1 or \
                     more), for each of its attempts in the resumed run, instead of its usual \
                     limit; later steps keep theirs. Needs `from_step`, and that step must be an \
                     agent step. For an item whose run stopped at an agent's turn limit twice in \
                     a row (its `parked_reason` gives the command). An agent may make such a \
                     retry once for an item, when the worktree changed between the two stops and \
                     the item is under its cost cap, as the item's `agent_may` says; otherwise \
                     it is refused with `agent_not_allowed`",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_queue_branch_suites",
            "The device suites on a base branch (#4491), which `[queue.branch_suites]` in a \
             repo's .conductor/pipeline.toml runs after every `merges_between_runs` of the \
             queue's merges into it, or only at the repo's release with \
             `runs_only_at_release = true`, when the queue starts no run by itself. `action` \
             show (the default) returns the state: the setting, `merges_counted` and \
             `merged_prs` since the last good commit, the run going on, the \
             last run and its result, and `hold` once the suites failed twice (the commit, the \
             failing tests and the PRs merged since the last good commit), while which the queue \
             merges nothing more into the base. `run` runs the suites again on the base's newest \
             commit (refused while one goes on), as `retry` of the watch mode allows; a pass lifts \
             the hold. `accept` lifts the hold without a pass: it is a person's decision, refused \
             for an agent in every watch mode. Same as `conductor queue branch-suites`.",
            schema_typed(&[
                ("repo", "string", "The repo's slug", true),
                (
                    "base",
                    "string",
                    "The base branch, such as `release/2.9`",
                    true,
                ),
                (
                    "action",
                    "string",
                    "show (default), run or accept",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_queue_show",
            "Everything about one queue item in one call, read only: `shown_state` (the word \
             `queue status` shows), `item` (the item exactly as conductor_queue_status has it, \
             with `agent_may`), `waits` (what it waits for, by `kind`: `check` with the ready \
             check's questions in full, `gate` with the runs down to the gate (`path`), its \
             `prompt`, `run_id`, `step_id` and `agent_may`, `blockers`, or `other` with the \
             `detail` text), `failure` (`chain`: each run from the one that failed down to the \
             failed step, and that step's full `error`), `running` (each run from the item's \
             run down to the deepest, with its current step and `running_secs`), `review` (the \
             newest finished review's verdict, `commit` and `blocking` findings with file, line \
             and text) and `next` (the commands that can come next: the retry options, the gate's \
             approve and reject commands with its run and step IDs, or answer, recheck and \
             approve). Nothing is cut. It reads the local database without asking GitHub, so \
             blockers are as the runner last stored them, and it records nothing. Call it for a \
             gate, a failed item or a held ticket instead of combining conductor_queue_status, \
             conductor_get_run and conductor_get_review. Same JSON as `conductor queue show \
             <ticket> --json`.",
            schema_typed(&[(
                "ticket",
                "string",
                "The ticket: `<repo>#<n>`, a bare number, a ticket ULID or a queue item id",
                true,
            )]),
        ),
        Tool::new(
            "conductor_queue_recheck",
            "Check a queued ticket that hasn't started again, whatever its ready check said \
             (`check.state` `passed`, `held`, `failed` or `overridden` in \
             `conductor_queue_status`). The stored verdict is forgotten and the check is due at \
             once, without waiting for edits to settle; the ticket doesn't start before the check \
             ends, and it keeps its place in the queue and its blockers. If the check finds the \
             ticket not ready, it is held as usual. Call it after editing a ticket that passed: \
             an edit alone only checks a held ticket again. Refused, with the reason, for a \
             ticket that started or finished, one added without the check, one whose check was \
             skipped, and in a repo with `queue_check = false`. When the check is already due or \
             running, nothing changes and the answer says so. Same as `conductor queue recheck`.",
            schema_typed(&[(
                "ticket",
                "string",
                "The ticket: `<repo>#<n>`, a bare number, a ticket ULID or a queue item id",
                true,
            )]),
        ),
        Tool::new(
            "conductor_queue_answer",
            "Answer a queued ticket its ready check held as not ready (`check.state` `held` in \
             conductor_queue_status), in one call: post `body` as a comment on its GitHub issue \
             with the `gh` account in use, sync the issue (its \"blocked by\" links and the state \
             of each blocker, and each blocker that is a synced ticket), then check it again as \
             conductor_queue_recheck does. Use it instead of checking the text, posting the \
             comment and rechecking one by one. Refused, posting nothing, for a ticket that isn't \
             held as not ready (`queue_item_not_held`), one that isn't a GitHub issue \
             (`queue_answer_not_github`), an empty body (`queue_answer_empty`), a body that names \
             a private registered repo (reword it without the name and call again) and whatever \
             conductor_queue_recheck refuses; needs `answer_holds`. If the sync or the check fails \
             after the post, the comment stays: the error says it was posted and names the command \
             to run next. Don't post it again. Same as `conductor queue answer`.",
            schema_typed(&[
                (
                    "ticket",
                    "string",
                    "The ticket: `<repo>#<n>`, a bare number, a ticket ULID or a queue item id",
                    true,
                ),
                (
                    "body",
                    "string",
                    "The answer to post on the issue, in markdown",
                    true,
                ),
            ]),
        ),
        Tool::new(
            "conductor_queue_fixing",
            "Mark a failed queue item as being fixed, with a short note, so it stops needing a \
             person: `needs_person` is false, it shows as waiting with the note (`being_fixed` \
             in conductor_queue_status), the runner doesn't start it, the items behind it keep \
             waiting, and conductor_queue_wait doesn't return for it. The mark lasts `hours` \
             (default 4, 1 to 24); after that the item is failed again and `queue.item_parked` \
             fires again. A retry ends the mark, and so does `clear`. Marking it again replaces \
             the note and restarts the clock. Refused for an item that isn't failed (a sign-off, \
             an item found already fixed or one waiting on another each say what to do). Same as \
             `conductor queue fixing`.",
            schema_typed(&[
                (
                    "ticket",
                    "string",
                    "The ticket: `<repo>#<n>`, a bare number, a ticket ULID or a queue item id",
                    true,
                ),
                (
                    "note",
                    "string",
                    "What is being done about it, at most 200 characters; required unless clear",
                    false,
                ),
                (
                    "hours",
                    "integer",
                    "How many hours the mark lasts, 1 to 24 (default 4)",
                    false,
                ),
                (
                    "clear",
                    "boolean",
                    "Remove the mark instead: the item is failed again and needs a person",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_queue_hold",
            "Hold a queue item's merge until another queued ticket merges (or is closed as \
             fixed). For a `pending`, `ready`, `running`, `gated`, `approved`, `preparing` or \
             `prepared` item; refused for \
             one that is parked, failed, merging or finished (use conductor_queue_retry with \
             `after` for a failed item). The item keeps its state and its run goes on, and it \
             still prepares its PR; only its merge waits, and prepared items behind it may merge \
             first. It needs no \
             person while it holds, and conductor_queue_status shows the hold as `waiting_after` \
             with `hold` true. If the other ticket fails, needs a person or leaves the queue, the \
             hold ends and the item is parked as a failed merge with the reason once it is \
             approved; conductor_queue_retry then runs its merge again. `clear` ends the hold. \
             Holding it again replaces the hold. Same as `conductor queue hold`.",
            schema_typed(&[
                (
                    "ticket",
                    "string",
                    "The ticket: `<repo>#<n>`, a bare number, a ticket ULID or a queue item id",
                    true,
                ),
                (
                    "after",
                    "string",
                    "The queued ticket whose merge it waits for (`<repo>#<n>`, a bare number, a \
                     ticket ULID or a queue item id); required unless clear",
                    false,
                ),
                (
                    "clear",
                    "boolean",
                    "End the hold instead: the item merges at its turn",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_queue_run",
            "Start the queue runner, a detached process (one per machine) that starts ready \
             queue items while fewer than `[queue] max_concurrent` (default 1) are running, \
             watches their runs and moves each item along: running, gated while a human gate \
             waits (which frees the slot), approved when the run completes with an approved \
             review. A run that fails (or is cancelled, or ends without an approved review) \
             marks its item failed (state `parked`) with the failing step and error and sends a \
             `queue.item_parked` notification; every item that depends on it waits on it \
             (`waiting on <repo>#<n>`) while independent items keep starting; `conductor_queue_retry` \
             re-queues it. A usage-limit failure is not a failure: the item keeps running \
             and resumes after the reset. A run whose engine died is resumed too, also one \
             started outside the queue, at most `[general] auto_resume_limit` times; then its \
             item fails. Nothing else resumes a dead run. An approved item's PR is prepared \
             next by prepare-merge (preparing, then prepared), side by side with others' and \
             limited only by the agent and compute pools, then merged one at a time per repo and \
             base by merge-prepared (merging, then merged; failed with the reason and a \
             notification when it refuses). When merge-prepared finds the PR needs preparing \
             again, the item goes back to preparing; nothing failed. A repo whose pipeline base \
             has no merge-prepared merges with verify-and-merge in one run instead. When the review was a COMMENT because the PR changes \
             the review pipeline, the merge asks a person at its `human_review` gate; in a repo \
             with a pipeline base before 0.31.0 the item waits for a sign-off instead, with a \
             notification, and `conductor_queue_approve` resumes it. `queue.empty` fires when nothing is left to \
             run. A usage-admission refusal of a ticket run holds ticket runs until the \
             window resets; merges are still checked, and a refused merge holds both. If a \
             runner is already running, reports it, cancels its pending stop and clears a usage \
             hold so the next launch is checked again. See the runner's state in `conductor_queue_status`.",
            schema(&[]),
        ),
        Tool::new(
            "conductor_queue_stop",
            "Ask the queue runner to stop starting items and exit at its next poll. Runs \
             already started keep going in their own processes, but no runner records them \
             ending or merges approved PRs until `conductor_queue_run` starts a new runner, \
             which picks them up again. Nothing queued starts until then, while runs started \
             outside the queue still get their pool places. To hold the queue and keep the runner \
             up, use \
             conductor_queue_pause.",
            schema(&[]),
        ),
        Tool::new(
            "conductor_queue_pause",
            "Pause the queue without stopping its runner: runs in flight keep going, and the \
             runner still records the ones that end, resumes runs after a usage limit or a dead \
             engine and keeps its claim, but starts no ticket run and no ticket check. With \
             `let_merges_finish` it still merges approved items, so the queue drains; without \
             it they wait too. With `in_flight` it also pauses the run of each item under way \
             at its next step (conductor_pause_run), leaving a run someone had paused before \
             as it is; conductor_queue_resume resumes exactly the runs it paused, before \
             anything new starts. `except` leaves the named tickets out: they start, go on and \
             merge as usual, and go first in a pool's line. Stored, so it holds with no runner \
             running and outlasts conductor_queue_stop + conductor_queue_run; `for` ends it by \
             itself. Pausing a paused queue replaces the pause and keeps the record of the runs \
             it paused. conductor_queue_status shows it as `runner.pause`, and an item whose \
             run is paused has `wait` `paused` and doesn't count as in flight. Same as \
             `conductor queue pause`.",
            schema_typed(&[
                (
                    "reason",
                    "string",
                    "Why the queue is paused, at most 200 characters",
                    false,
                ),
                (
                    "for",
                    "string",
                    "End the pause by itself after this long: 30m, 2h, 1d (at most 30 days). \
                     Without it the pause lasts until conductor_queue_resume",
                    false,
                ),
                (
                    "let_merges_finish",
                    "boolean",
                    "Still merge approved items while paused (default false)",
                    false,
                ),
                (
                    "in_flight",
                    "boolean",
                    "Also pause the runs of the items under way at their next step (default \
                     false)",
                    false,
                ),
                (
                    "except",
                    "string",
                    "Tickets to leave out, as `N` or `repo#N`: a comma-separated string or an \
                     array of strings",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_queue_resume",
            "End the queue pause (conductor_queue_pause): first resume the runs its \
             `in_flight` paused, and no others, then the runner's next poll starts the next \
             item. Says whether a pause was in force and which runs it resumed. Same as \
             `conductor queue resume`.",
            schema(&[]),
        ),
        Tool::new(
            "conductor_queue_milestone_report",
            "How long a milestone took and where the time went, for the queue's tickets whose base \
             is `release/<milestone>`. Lengths are in milliseconds. `wall_ms` runs from the first \
             ticket queued to the last merge (to now while none is merged); `running_ms` is the \
             time with any run going, where runs that overlap count once; `active_ms` is that less \
             the time in which the runs only waited. `waits_ms` has the waits by kind, which can \
             overlap: `gate` (a person), `pool`, `external` (CI), `usage` (a usage limit) and \
             `stopped` (a failed or stopped run until its resume). `pool` is null, not 0, unless \
             `pool_waits_recorded` is `all` (else `some` or `none`): say it wasn't recorded. \
             `pool_waits` lists the pools waited for, the longest `waited_ms` first, each with \
             `pool`, `waited_ms` and `longest_ms` (the longest single wait), without the time a \
             pool was held for a usage limit: each ticket's own waits added up, so two tickets \
             that wait at once both count and it can be more than `waits_ms.pool`; `[]` when \
             nothing waited, null unless `pool_waits_recorded` is `all`. \
             `idle` lists the stretches with nothing running (`from`, `to`, `label` says why, \
             `item` is the ticket it names or null; `unknown` when no record explains it). \
             `tickets` has `ticket`, `queued_at`, `started_at`, `merged_at` (each null when \
             unknown), `working_ms` and `pool_waits` (its own runs' waits by pool, where \
             overlapping waits count once and not while a step of the ticket worked; null unless \
             recorded for all of its runs). `chain` is the tickets that set the end, first to last: \
             each blocked the next. Reads only the database. Same JSON as `conductor queue \
             milestone-report --json`.",
            schema(&[
                ("milestone", "The milestone, such as 1.2.0", true),
                ("repo", "Repo slug (e.g. my-repo)", true),
            ]),
        ),
        Tool::new(
            "conductor_queue_recap",
            "What happened in the queue since a time, from the database only. `merged`: the \
             items whose merge ended in the window, each with `pr_number`, `merged_at` and the \
             cost of its ticket, prepare and merge runs with their child runs (`*_cost_usd`, null \
             without that run; `cost_usd` the sum). `waiting`: the items that need a person now, \
             by the rule of `conductor queue wait` (`kind` gate, failed, sign_off, already_fixed \
             or not_ready, `reason`, `detail`, `since`); cost and usage outcomes aren't listed. \
             `agent_actions`: what agents did in the window (`kind` gate_approve, gate_reject, \
             approve, retry, fixing, fixing_clear or recheck, with `detail` and `note`). \
             `not_recorded`: gate answers from before conductor recorded who answered; say that \
             who answered isn't known, never guess it. `events`: added, runner_started (the \
             latest start only), usage_hold and failure_fixed. `totals`: `cost_usd` and \
             `run_ms` of the window, and the count `merged`. Times are RFC 3339. Same JSON as \
             `conductor queue recap --json`.",
            schema(&[
                (
                    "since",
                    "The start of the window: a duration back in m, h or d (8h), or an RFC 3339 \
                     time. Default 12h",
                    false,
                ),
                ("repo", "Only this repo's items and actions (e.g. my-repo). Default every repo", false),
            ]),
        ),
        Tool::new(
            "conductor_queue_pool_list",
            "The queue's pools, in which runs and queue items take turns: `agent` (agent steps), \
             `check` (ticket checks), one `merge:<repo>/<base>` per merge lane, `compute` (builds \
             and test suites), `external` (steps that wait on GitHub's CI or another outside \
             source) and the repos' own. \
             Each of `pools` has `key` (the name the other pool tools take), `id` (for the web \
             routes), `is_pattern`, `size` (its size, an object tagged by `kind`: `limited` with \
             `places` (its places now), `default` (the config's, null when none) and `live` (a \
             size set live, `{places, until}` with `until` null when it stays until a reset; null \
             when none); `unlimited` (no limit: nobody waits); `external` (no limit, and its \
             holders wait on an outside source); `not_configured` (nothing sizes it any more, so \
             it has no places). Show a pool of a `kind` you don't know without a size), \
             `sized_by` (the key or pattern the size comes from), and `holders` and \
             `waiters` (the next one first), each with `label` (its ticket or workflow), `holder` \
             and `since`. A `holder` of kind `process` is a command run with `conductor queue pool \
             run`; its `label` is the command, with the run and step or the process ID it belongs \
             to. There can be more holders than places after a size was lowered. `capacity`, \
             `unlimited`, `external`, `default_capacity`, `override_capacity` and `override_until` \
             are deprecated: they say what `size` says, keep their values, and a later release \
             removes them. \
             `assignments` says which runs use which pool: `workflow` (`*` for every workflow \
             without an assignment of its own), `repo` (null for all), `runs` (`queue`: the runs \
             the queue starts; `outside`: all others), `pool` (null: they take no place), `source` \
             (`live`, `config` or `built_in`) and `until` (when a live one ends by itself). Of \
             several that fit a run the most specific counts. `unpooled` lists the running steps \
             in no pool, oldest first, each with `repo`, `ticket` (null without one), `workflow`, \
             `run_id`, `step` and `since`. `waiter_ranks` says where each waiter stands: `pool`, \
             `holder`, `priority` (lower first), `rank` (0 first, after any move-up of a long \
             wait; null for `outside` and `gate`) and `key` (`merge`, `prepare`, `review` or \
             `implement`, the stage of its ticket; `outside`, a run started outside the queue; \
             `gate`, a run answered at a gate; null when unknown). Reads only the database, also \
             with no runner running. Same JSON as `conductor queue pool list --json`.",
            schema(&[]),
        ),
        Tool::new(
            "conductor_queue_pool_set",
            "Change how many places a pool has while the queue runner goes on: it applies at its \
             next poll, wins over the config, and outlasts conductor_queue_stop + \
             conductor_queue_run until conductor_queue_pool_reset or the end of `for`. Lowering a \
             size stops nothing: whoever has a place keeps it until it is done. Returns `pools`, \
             the pools the change touched as they are now. More `agent` places use up the Claude \
             usage window faster, so a change of `agent` also returns `usage`, the latest \
             reading (as conductor_usage). Same as `conductor queue pool set`.",
            schema_typed(&[
                (
                    "pool",
                    "string",
                    "The pool's `key` from conductor_queue_pool_list: `agent`, \
                     `merge:<repo>/<base>`, or a pattern such as `merge:*`, whose size each pool \
                     it sizes gets. `external` has no limit, so it is refused",
                    true,
                ),
                (
                    "capacity",
                    "integer",
                    "The number of places; 0 holds the pool, so nobody gets a new place",
                    true,
                ),
                (
                    "for",
                    "string",
                    "Go back to the config's size by itself after this long: 30m, 2h, 1d (at most \
                     30 days). Without it the size lasts until conductor_queue_pool_reset",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_queue_pool_reset",
            "Give a pool its size from the config back, as the queue runner last recorded it when \
             it started. Returns `pools`, the pools it touched as they are now, and \
             `had_override`, false when no live size was set on that key (when a pattern's live \
             size applies, `sized_by` names the pattern to reset). Same as `conductor queue pool \
             reset`.",
            schema(&[(
                "pool",
                "The `key` of the pool or pattern whose size was set live",
                true,
            )]),
        ),
        Tool::new(
            "conductor_queue_pool_assign",
            "Choose the pool in which a workflow's runs take their places, for the runs that \
             start from now on; a run keeps the pool it started with. It outlasts \
             conductor_queue_stop + conductor_queue_run and wins over the config until \
             conductor_queue_pool_unassign or the end of `for`. Of several assignments the most \
             specific wins: a workflow in one repo, a workflow, `*` in one repo, `*`. A run \
             started outside the queue then takes one place per agent step, ahead of the queue's \
             own items, and waits for it when the pool is full, also with no runner running. \
             Returns `assigned`, `still_win` (the more specific assignments this doesn't change, \
             each with the `command` that would), `capacity`, `warnings` and `message`, all of it \
             in words. Same as `conductor queue pool assign`.",
            schema_typed(&[
                (
                    "workflow",
                    "string",
                    "The workflow, or `*` for every workflow without an assignment of its own",
                    true,
                ),
                (
                    "pool",
                    "string",
                    "The pool's `key` from conductor_queue_pool_list, a new name (with \
                     `capacity`), or `none`: the runs take no place. `none` isn't possible for \
                     the runs the queue starts",
                    true,
                ),
                (
                    "repo",
                    "string",
                    "Only for runs in this repo (its slug)",
                    false,
                ),
                (
                    "runs",
                    "string",
                    "`queue` (the runs the queue starts), `outside` (all others, the default) or \
                     `all`",
                    false,
                ),
                (
                    "capacity",
                    "integer",
                    "How many places the pool gets. Needed for a pool that doesn't exist yet; on \
                     another it is conductor_queue_pool_set, with the same `for`",
                    false,
                ),
                (
                    "for",
                    "string",
                    "Go back to the config's or the built-in assignment by itself after this \
                     long: 30m, 2h, 1d (at most 30 days). Without it the assignment lasts until \
                     conductor_queue_pool_unassign",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_queue_pool_unassign",
            "Remove a live pool assignment, so that the config's or the built-in one counts again \
             for the runs that start from now on. Returns `removed`, `now` (what those runs use \
             instead), `remaining` (without `repo`: the live assignments of the workflow for \
             single repos, which stay, each with the `command` that removes it) and `message`. \
             Same as `conductor queue pool unassign`.",
            schema(&[
                ("workflow", "The workflow, or `*`", true),
                ("repo", "Remove the assignment for this repo (its slug)", false),
                (
                    "runs",
                    "`queue`, `outside` or `all` (the default): for which runs to remove it",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_usage",
            "Latest Claude usage-window reading recorded from conductor's agent runs: 5-hour and \
             7-day utilization, resets_at for each, and the reading's age in seconds, plus an \
             `estimate` of the current usage (the reading plus k points per dollar of cost \
             recorded since it, and k). Read-only: never probes. Same JSON as `conductor usage \
             --json`, which probes when the reading is stale.",
            schema(&[]),
        ),
        Tool::new(
            "conductor_needs_you",
            "Every open request for a person to answer, across repos, oldest first: gates on \
             runs outside the queue, queue items at a gate, failed, held for sign-off, not \
             ready or already fixed, runs outside the queue that failed, \
             stopped or need a resume in the last 2 days and that nobody has dealt with (kind \
             `failed`, subject `run`), and running script steps that wait for a \
             person (kind `script_wait`, whose `asks` is the script's message and which has no \
             actions: tell the owner; the script goes on once they have done it), and Claude \
             sessions' permission requests (kind `permission`, with no actions: it is answered \
             in the session, not in conductor). Claimed requests are included, with \
             `request.claim` set. Each entry has the `request` (kind, subject, asker, asks, \
             who, since, actions, claim, gate; `gate` has the `run_id` and `step_id` of the gate \
             that asks, null when none does; `who` is who may act: person, agent or either, \
             always person today) and `about` (repo, ticket, title, url, workflow, run_id, \
             pr_number, run_error: why the run in `run_id` failed, null when it didn't). Same \
             JSON as `conductor needs-you --json` and `GET /api/needs-you`. \
             Answer a request with `conductor_approve_gate` / `conductor_reject_gate` (with \
             `gate`'s `run_id` and `step_id`, or a queue item's `ticket` and the `step_id`), \
             `conductor_queue_approve` or `conductor_queue_retry`; a failed run outside the \
             queue with \
             `conductor_resume_run` (when its `retry` action has the option `resume`), \
             `conductor_run_workflow` or `conductor_dismiss_run`, which takes it off this list. \
             With `server` it reads another machine's requests, which none of these tools can \
             answer: tell the owner.",
            schema(&[(
                "server",
                server_arg_description("").as_str(),
                false,
            )]),
        ),
        Tool::new(
            "conductor_plan",
            "The open milestones of each GitHub repo in the owner's order, and what each waits \
             for. The order comes from `After: https://github.com/<owner>/<repo>/milestone/<number>` \
             lines in the milestones' descriptions; \"blocked by\" links stay what the queue \
             reads. `repos` by slug, each with `synced_at`, `error` (why the last sync failed), \
             `sync_requested` (its data was older than 5 minutes or never synced, so a sync was \
             asked of the API server) and `milestones` in the plan's order (null when never \
             synced): `number`, `title`, `url`, `order_given` (false for those listed last, by \
             number, with no order given), `after` (the still open milestones its own lines \
             name: `repo`, `number`, `title`, which is null for a repo never synced), `tickets` \
             (`closed` and `total`, umbrellas not counted) and `state`: `kind` running (a ticket \
             of it is in this machine's queue and not finished), done (it has tickets and all \
             are closed), waits (with `waits_for`: `kind` milestone, or ticket with `ticket` and \
             its open outside `blocker`) or ready. `warnings` are lines that can't be followed: \
             `kind` not_an_address (`repo`, `number`, `text`), circle (`milestones`), \
             not_registered (`repo`, `number`, `url`) or sync_request_failed (`repo`, `error`: \
             asking for a sync failed). Reads only stored data and never asks \
             GitHub. Same JSON as `conductor plan --json`.",
            schema_typed(&[(
                "repo",
                "string_list",
                "Only these repos: slugs, as an array of strings or comma-separated (default: \
                 every GitHub repo). An unknown repo is an error",
                false,
            )]),
        ),
        Tool::new(
            "conductor_list_repos",
            "List all registered repos and their slugs. Includes active run counts per repo \
             (running, waiting, pending) so you can triage work across repos at a glance. \
             Use this to discover valid repo slugs required by other conductor tools. \
             Also available as resources: `conductor://repos` (full list) and `conductor://repo/{slug}` (single repo detail).",
            schema(&[]),
        ),
        Tool::new(
            "conductor_resume_run",
            "Resume a failed or paused workflow run from its last failed step, in its own process on the installed conductor. \
             Use conductor_get_run to check the run status before resuming. A run waiting at a \
             gate whose engine is still alive resumes itself after approval, so don't resume it. \
             A run that is still marked running is resumed only when its engine died. \
             A child run is resumed through the root run of its tree. A queue item's current run is \
             resumed by the queue runner, only while the item is failed and offers a resume, and \
             takes no model, max_turns or force; see conductor_queue_status and conductor_queue_retry. \
             Refused like conductor_run_workflow when it would not fit in the usage window; pass force: true to override.",
            with_force(schema_typed(&[
                ("run_id", "string", "Workflow run ID to resume", true),
                (
                    "from_step",
                    "string",
                    "Optional: resume from this specific named step (of the root run, for a child run) instead of the last failed step. Use `conductor_get_run` to list step names for this run before specifying a value.",
                    false,
                ),
                (
                    "model",
                    "string",
                    "Optional: override the Claude model for resumed agent steps",
                    false,
                ),
                (
                    "max_turns",
                    "integer",
                    "Optional: give the agent step `from_step` names a limit of this many turns (1 or more), for each of its attempts in this run, instead of its usual limit; later steps keep theirs. Needs `from_step`. A resume without it has the usual limits again.",
                    false,
                ),
            ])),
        ),
        Tool::new(
            "conductor_get_worktree",
            "Get rich detail for a single worktree: branch, status, path, model, \
             linked ticket, associated PR with CI status, and latest agent/workflow run. \
             Also available as the `conductor://worktree/{repo}/{slug}` resource.",
            schema(&[
                ("repo", "Repo slug", true),
                ("slug", "Worktree slug or branch name (e.g. feat/my-feature)", true),
            ]),
        ),
        Tool::new(
            "conductor_get_step_log",
            "Retrieve a workflow step's agent log. Defaults to the agent's final result \
             message (mode=result), with a header showing the step status, agent run id and \
             step error. mode=tail returns the last N log messages (lines, default 20, max \
             200); mode=full returns the whole log, which can be hundreds of KB; mode=prompt returns the \
             prompt the agent was given, as stored on its run, with its length in characters and \
             any run-time prompt warnings (agent steps only); mode=timeline shows where a running \
             or finished step's time went: the agent's text updates with the commands between them \
             and their durations, and the share of time spent in commands (agent steps only). Use this to \
             diagnose step failures. The step must have an associated agent run (gate steps \
             and skipped steps do not have logs). For a script step the log is the script's \
             stderr and any stdout outside FLOW_OUTPUT (the last ~64 KiB of the latest attempt); \
             result mode returns all of it and tail mode its last lines.",
            schema_typed(&[
                ("run_id", "string", "Workflow run ID", true),
                ("step_name", "string", "Step name (as shown in conductor_get_run output)", true),
                (
                    "mode",
                    "string",
                    "One of 'result' (default; the final result message), 'tail' (last N messages), 'full' (whole log), 'prompt' (the stored prompt) or 'timeline' (where the time went)",
                    false,
                ),
                (
                    "lines",
                    "integer",
                    "Number of messages for mode=tail (default 20, max 200)",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_list_prs",
            "List open pull requests for a repo. Returns PR number, title, URL, branch, \
             author, draft status, review decision, and CI status for each open PR. \
             When a local conductor worktree is linked to a PR's branch, the output also \
             includes worktree_slug and worktree_status for that PR.",
            schema(&[("repo", "Repo slug (e.g. my-repo)", true)]),
        ),
        Tool::new(
            "conductor_validate_workflow",
            "Validate a workflow definition. Checks for missing agents, missing prompt \
             snippets, cycles, and semantic errors (dataflow, required inputs). \
             Returns pass/fail status and a list of errors if any are found.",
            schema(&[
                ("repo", "Repo slug (e.g. my-repo)", true),
                ("workflow", "Workflow name (without .wf extension)", true),
                (
                    "worktree",
                    "Worktree slug or branch name. Required when the workflow only exists on a feature branch, not on main.",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_workflow_diagram",
            "Draw a workflow as a Mermaid flowchart (format mermaid, the default) or as its \
             graph in JSON (format json), as `conductor workflow diagram` does. The workflow \
             is resolved by name like a run (worktree, repo, then the pinned pipeline base), \
             or read from a .wf `file` or a .wft `template_file`. It is validated first and \
             the steps with errors are marked; errors never stop the drawing. An unknown \
             workflow, a file that doesn't parse or a `focus` that names no step is an error.",
            schema_typed(&[
                (
                    "repo",
                    "string",
                    "Repo slug (e.g. my-repo); optional with file or template_file",
                    false,
                ),
                (
                    "workflow",
                    "string",
                    "Workflow name (without .wf); required unless file or template_file is given",
                    false,
                ),
                (
                    "worktree",
                    "string",
                    "Worktree slug or branch name, to draw the workflow as that branch has it",
                    false,
                ),
                (
                    "depth",
                    "integer",
                    "Levels of `call workflow` to draw as the child's own graph (default 0: each is one node)",
                    false,
                ),
                (
                    "collapse_do",
                    "boolean",
                    "Draw each plain `do { … }` block as one node",
                    false,
                ),
                (
                    "focus",
                    "string",
                    "Draw only this step and what it contains",
                    false,
                ),
                ("format", "string", "'mermaid' (default) or 'json'", false),
                ("file", "string", "Path of a .wf file to draw instead of a workflow by name", false),
                (
                    "template_file",
                    "string",
                    "Path of a .wft workflow template whose body to draw",
                    false,
                ),
                (
                    "no_validate",
                    "boolean",
                    "Skip validation, so no step is marked with errors",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_pipeline_drift",
            "Compare a repo's .conductor/ (workflows, scripts, agents, prompts, schemas, tests) \
             with conductor-ai's pipeline: the git ref `base` when given, else the base pinned in the \
             repo's .conductor/pipeline.toml (downloaded on first use), else the installed \
             version's tag. Returns the same JSON as \
             `conductor pipeline drift --json`: unchanged copies, overrides (lines added and \
             removed), missing and repo-only files, and `drift` (true when there are overrides \
             or missing files). With `since` (a released base version), overrides whose base \
             copy changed between that version and the reference are marked `base_changed`, \
             carry the base's diff in `base_diff` and are listed first. The first use of a \
             pinned or `since` base downloads it, and the first use of a git ref without a \
             registered conductor-ai checkout clones conductor-ai, both over the network.",
            schema(&[
                ("repo", "Repo slug (e.g. my-repo)", true),
                (
                    "base",
                    "conductor-ai git ref to compare with (default: the repo's pinned base, else the installed version's tag, vX.Y.Z)",
                    false,
                ),
                (
                    "since",
                    "Released base version X.Y.Z: mark overrides whose base copy changed since it, with the base's diff",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_pipeline_bump",
            "Move a registered repo to a newer pipeline base and open the PR. In a conductor \
             worktree (chore-pipeline-base-X-Y-Z) it rewrites the pin in .conductor/pipeline.toml, \
             fetches the base, deletes every repo file identical to it and every unchanged copy of the old base (listed \
             separately; `keep_stale` keeps those as overrides marked stale), warns about each deleted \
             path named under .github/, and lists the overrides that remain (never deleted), then runs \
             `workflow validate --all` and the dry-run smokes of ticket-to-pr, iterate-pr, review-pr, \
             quick-fix-pr and verify-and-merge. A failed check is a tool error naming it and the \
             worktree path, with nothing committed or pushed. Otherwise it commits .conductor/, pushes \
             and opens a PR listing the deleted files, the overrides kept, the checks and `## Smokes`, \
             and the release notes of every version skipped. Returns the same JSON as \
             `conductor pipeline bump --json`. It takes a minute or more (downloads, validate, five \
             smokes, push). Without `ticket`, the smokes of ticket-to-pr and quick-fix-pr use the repo's most recent \
             known ticket (open first), without linking or closing it; they are skipped only when \
             conductor knows no ticket of the repo.",
            schema_typed(&[
                ("repo", "string", "Repo slug (e.g. my-repo)", true),
                ("version", "string", "Base version to move to, X.Y.Z (newer than the repo's pin)", true),
                (
                    "ticket",
                    "string",
                    "Conductor ticket ID: links the worktree (the smokes use it) and adds the issue number to the PR title and a Closes line; without it the smokes use the repo's most recent known ticket",
                    false,
                ),
                (
                    "from",
                    "string",
                    "Branch the worktree starts from and the PR targets (default: the repo's default branch)",
                    false,
                ),
                (
                    "dry_run",
                    "boolean",
                    "Only report what would be deleted and kept: no worktree, checks or PR (default false)",
                    false,
                ),
                (
                    "keep_stale",
                    "boolean",
                    "Keep repo files identical to the old base (but not the new one) as overrides instead of deleting them (default false)",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_register_repo",
            "Register a repo with conductor. The slug is derived from the remote URL \
             (e.g. 'https://github.com/acme/my-repo' → slug 'my-repo'). \
             If local_path is not provided, the repo is cloned to ~/.conductor/workspaces/<slug>/main \
             (a failed clone registers nothing). \
             After registering, the repo is available to all other conductor tools.",
            schema(&[
                ("remote_url", "Remote URL of the repo (e.g. https://github.com/acme/my-repo), or the path to an existing local checkout (its origin remote is used)", true),
                (
                    "local_path",
                    "Existing local checkout of the repo (optional; must exist. Without it conductor clones to ~/.conductor/workspaces/<slug>/main)",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_unregister_repo",
            "Unregister a repo from conductor. Non-destructive: only removes the conductor \
             DB record — the local directory is not modified or deleted.",
            schema(&[("repo", "Repo slug to unregister (e.g. my-repo)", true)]),
        )
        .with_annotations(ToolAnnotations::new().destructive(false).read_only(false)),
        Tool::new(
            "conductor_update_repo",
            "Change a registered repo's slug, paths or remote URL in place, keeping its id so \
             its tickets, worktrees, runs and queue items stay attached. Pass at least one of \
             remote_url, slug, local_path or workspace_dir. Conductor moves no folders: move \
             the checkout and workspace first. remote_url also repoints a GitHub issue source \
             that named the old remote and is allowed at any time; slug, local_path and \
             workspace_dir are refused while a workflow run or queue item of the repo is \
             active. Path changes rewrite the worktree paths and run `git worktree repair`. \
             After a slug change, the config.toml keys that still name the old slug are listed.",
            schema(&[
                ("repo", "Slug of the repo to change (e.g. my-repo)", true),
                ("remote_url", "New remote URL", false),
                ("slug", "New slug; refused when another repo has it", false),
                (
                    "local_path",
                    "New path of the main checkout, already moved there; must be the same repo",
                    false,
                ),
                (
                    "workspace_dir",
                    "New workspace directory for worktrees, already moved there",
                    false,
                ),
            ]),
        )
        .with_annotations(ToolAnnotations::new().destructive(false).read_only(false)),
        Tool::new(
            "conductor_delete_ticket",
            "Delete a ticket from conductor by its source key (repo, source_type, source_id). \
             Cleans up associated workflow run links before deleting.",
            schema(&[
                ("repo",        "Repo slug",                                           true),
                ("source_type", "Source identifier, e.g. 'github', 'jira', 'linear'",  true),
                ("source_id",   "Unique ID in the source system",                       true),
            ]),
        )
        .with_annotations(ToolAnnotations::new().destructive(true).read_only(false)),
        Tool::new(
            "conductor_list_templates",
            "List available workflow templates (built-in scaffolding). Returns template name, \
             description, version, target types, and hints for each embedded template.",
            schema(&[]),
        ),
        Tool::new(
            "conductor_instantiate_template",
            "Generate an agent prompt to instantiate a workflow template for a repo. \
             Returns the full prompt that an agent should use to customize and write \
             the workflow file. Use conductor_list_templates first to see available templates.",
            schema(&[
                ("template", "Template name (from conductor_list_templates)", true),
                ("repo", "Repo slug", true),
                (
                    "worktree",
                    "Worktree slug (optional; uses repo root if omitted)",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_create_gh_issue",
            "Create a GitHub issue in a registered repo. Returns the issue number and URL. \
             Optionally files it in an open milestone and links it to a conductor run for tracking.",
            schema_typed(&[
                ("repo", "string", "Repo slug (registered conductor repo)", true),
                ("title", "string", "Issue title", true),
                ("body", "string", "Issue body (markdown)", true),
                (
                    "labels",
                    "string_list",
                    "Label names: an array of strings or a comma-separated string (optional)",
                    false,
                ),
                (
                    "milestone",
                    "string",
                    "Milestone title to file the issue in (optional; must be an open milestone in the repo, otherwise the call fails and lists them)",
                    false,
                ),
                (
                    "run_id",
                    "string",
                    "Run to link the issue to (optional): an agent run ID, or a workflow run ID, which links to the agent run that drives that workflow. An unknown ID fails before the issue is created.",
                    false,
                ),
            ]),
        ),
        Tool::new(
            "conductor_upsert_ticket",
            "Upsert a ticket from any external source into conductor. Idempotent on (repo, source_type, source_id). \
             Use this from a sync workflow to keep tickets current without modifying conductor-ai source code. \
             Dependency fields use replace semantics: `children` replaces all child relationships on every call \
             (omit children to leave existing children unchanged); `parent` replaces any existing parent relationship.",
            schema_typed(&[
                ("repo", "string", "Repo slug", true),
                ("source_type", "string", "Free-form source identifier, e.g. 'sdlc', 'linear'", true),
                ("source_id", "string", "Unique ID in the source system", true),
                ("title", "string", "Ticket title", true),
                ("state", "string", "open | in_progress | closed", true),
                ("body", "string", "Ticket body/description", false),
                ("url", "string", "URL to the ticket in the source system", false),
                ("labels", "string_list", "Label names (array of strings or comma-separated)", false),
                ("assignee", "string", "Assignee username or name", false),
                ("priority", "string", "Priority string", false),
                ("blocked_by", "string_list", "Source IDs (array of strings or comma-separated) of tickets that block this one", false),
                ("children", "string_list", "Source IDs (array of strings or comma-separated) of child tickets (this ticket is parent). REPLACES existing children on every call — include all children or previously set ones will be removed.", false),
                ("parent", "string", "Source ID of the parent ticket within the same source_type. Sets this ticket as a child of that parent. REPLACES any existing parent — last write wins.", false),
            ]),
        ),
        Tool::new(
            "conductor_get_ready_tickets",
            "Return open tickets that have no unresolved blockers and no active workflow run. \
             A ticket is ready when all tickets that block it are closed (and their workflow runs, if any, \
             are completed), and the ticket itself has no running or waiting workflow run. \
             Optionally scope to direct children of a parent ticket, filter by label, or cap results with limit.",
            schema_typed(&[
                ("repo", "string", "Repo slug (e.g. my-repo)", true),
                (
                    "root_ticket_id",
                    "string",
                    "Scope to direct children of this ticket ULID (optional)",
                    false,
                ),
                ("label", "string", "Filter by label name (optional)", false),
                ("limit", "integer", "Max tickets to return (optional)", false),
            ]),
        ),
    ]
}

pub(super) fn dispatch_tool(
    conductor: &Conductor,
    name: &str,
    args: &serde_json::Map<String, Value>,
    progress: Option<&dyn Fn(String)>,
) -> CallToolResult {
    // An unknown key would otherwise be dropped and its option silently defaulted.
    if let Some(valid) = tool_arg_names().get(name) {
        if let Some(err) = check_unknown_args(name, valid, args) {
            return err;
        }
    }
    match name {
        "conductor_list_tickets" => tickets::tool_list_tickets(conductor, args),
        "conductor_list_worktrees" => worktrees::tool_list_worktrees(conductor, args),
        "conductor_create_worktree" => worktrees::tool_create_worktree(conductor, args),
        "conductor_delete_worktree" => worktrees::tool_delete_worktree(conductor, args),
        "conductor_sync_tickets" => tickets::tool_sync_tickets(conductor, args),
        "conductor_run_workflow" => workflows::tool_run_workflow(conductor, args),
        "conductor_list_runs" => runs::tool_list_runs(conductor, args),
        "conductor_list_agent_runs" => agents::tool_list_agent_runs(conductor, args),
        "conductor_get_run" => runs::tool_get_run(conductor, args),
        "conductor_approve_gate" => gates::tool_approve_gate(conductor, args),
        "conductor_reject_gate" => gates::tool_reject_gate(conductor, args),
        "conductor_adopt_worktree" => worktrees::tool_adopt_worktree(conductor, args),
        "conductor_push_worktree" => worktrees::tool_push_worktree(conductor, args),
        "conductor_open_session" => worktrees::tool_open_session(conductor, args),
        "conductor_take_over_session" => worktrees::tool_take_over_session(conductor, args),
        "conductor_set_base_branch" => worktrees::tool_set_base_branch(conductor, args),
        "conductor_cancel_run" => runs::tool_cancel_run(conductor, args),
        "conductor_pause_run" => runs::tool_pause_run(conductor, args),
        "conductor_dismiss_run" => runs::tool_dismiss_run(conductor, args),
        "conductor_wait_run" => runs::tool_wait_run(conductor, args, progress),
        "conductor_list_workflows" => workflows::tool_list_workflows(conductor, args),
        "conductor_list_repos" => repos::tool_list_repos(conductor),
        "conductor_resume_run" => runs::tool_resume_run(conductor, args),
        "conductor_get_worktree" => worktrees::tool_get_worktree(conductor, args),
        "conductor_get_step_log" => runs::tool_get_step_log(conductor, args),
        "conductor_run_stats" => runs::tool_run_stats(conductor, args),
        "conductor_usage" => runs::tool_usage(conductor),
        "conductor_needs_you" => needs_you::tool_needs_you(conductor, args),
        "conductor_plan" => plan::tool_plan(conductor, args),
        "conductor_queue_status" => queue::tool_queue_status(conductor, args),
        "conductor_queue_wait" => queue::tool_queue_wait(conductor, args, progress),
        "conductor_queue_add" => queue::tool_queue_add(conductor, args),
        "conductor_queue_remove" => queue::tool_queue_remove(conductor, args),
        "conductor_queue_clear" => queue::tool_queue_clear(conductor, args),
        "conductor_queue_move" => queue::tool_queue_move(conductor, args),
        "conductor_queue_approve" => queue::tool_queue_approve(conductor, args),
        "conductor_queue_retry" => queue::tool_queue_retry(conductor, args),
        "conductor_queue_show" => queue::tool_queue_show(conductor, args),
        "conductor_queue_recheck" => queue::tool_queue_recheck(conductor, args),
        "conductor_queue_answer" => queue::tool_queue_answer(conductor, args),
        "conductor_queue_branch_suites" => queue::tool_queue_branch_suites(conductor, args),
        "conductor_queue_fixing" => queue::tool_queue_fixing(conductor, args),
        "conductor_queue_hold" => queue::tool_queue_hold(conductor, args),
        "conductor_queue_run" => queue::tool_queue_run(conductor),
        "conductor_queue_stop" => queue::tool_queue_stop(conductor),
        "conductor_queue_pause" => queue::tool_queue_pause(conductor, args),
        "conductor_queue_resume" => queue::tool_queue_resume(conductor),
        "conductor_queue_milestone_report" => queue::tool_queue_milestone_report(conductor, args),
        "conductor_queue_recap" => queue::tool_queue_recap(conductor, args),
        "conductor_queue_pool_list" => queue::tool_queue_pool_list(conductor),
        "conductor_queue_pool_set" => queue::tool_queue_pool_set(conductor, args),
        "conductor_queue_pool_reset" => queue::tool_queue_pool_reset(conductor, args),
        "conductor_queue_pool_assign" => queue::tool_queue_pool_assign(conductor, args),
        "conductor_queue_pool_unassign" => queue::tool_queue_pool_unassign(conductor, args),
        "conductor_get_review" => runs::tool_get_review(conductor, args),
        "conductor_list_prs" => prs::tool_list_prs(conductor, args),
        "conductor_validate_workflow" => workflows::tool_validate_workflow(conductor, args),
        "conductor_workflow_diagram" => workflows::tool_workflow_diagram(conductor, args),
        "conductor_pipeline_drift" => pipeline::tool_pipeline_drift(conductor, args),
        "conductor_pipeline_bump" => pipeline::tool_pipeline_bump(conductor, args),
        "conductor_register_repo" => repos::tool_register_repo(conductor, args),
        "conductor_unregister_repo" => repos::tool_unregister_repo(conductor, args),
        "conductor_update_repo" => repos::tool_update_repo(conductor, args),
        "conductor_delete_ticket" => tickets::tool_delete_ticket(conductor, args),
        "conductor_upsert_ticket" => tickets::tool_upsert_ticket(conductor, args),
        "conductor_get_ready_tickets" => tickets::tool_get_ready_tickets(conductor, args),
        "conductor_list_templates" => workflows::tool_list_templates(conductor, args),
        "conductor_instantiate_template" => workflows::tool_instantiate_template(conductor, args),
        "conductor_create_gh_issue" => issues::tool_create_gh_issue(conductor, args),
        _ => tool_err(format!("Unknown tool: {name}")),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// The `force` argument shared by the run and resume tools.
fn force_property() -> Value {
    json!({
        "type": "boolean",
        "description": "If true, start even if the usage admission check refuses (the run's projected 5-hour usage is over [usage] five_hour_max, or the 7-day estimate is over seven_day_max). The override is recorded on the run. Dry runs are never checked."
    })
}

/// `schema` with the boolean `force` property added.
fn with_force(base: Arc<serde_json::Map<String, Value>>) -> Arc<serde_json::Map<String, Value>> {
    let mut map = (*base).clone();
    if let Some(Value::Object(props)) = map.get_mut("properties") {
        props.insert("force".into(), force_property());
    }
    Arc::new(map)
}

#[cfg(test)]
mod tests {
    use super::test_helpers::make_test_conductor;
    use super::*;
    use serde_json::Value;

    #[test]
    fn queue_descriptions_name_the_merge_hold_prefix() {
        let tools = conductor_tools();
        let description_of = |name: &str| {
            let tool = tools.iter().find(|t| t.name == name).unwrap();
            tool.description.as_deref().unwrap_or_default().to_string()
        };
        for name in [
            "conductor_queue_status",
            "conductor_queue_approve",
            "conductor_queue_retry",
        ] {
            let description = description_of(name);
            assert!(
                description.contains(conductor_core::queue::MERGE_HOLD_PREFIX.trim_end()),
                "{name}: {description}"
            );
        }
        let status = description_of("conductor_queue_status");
        assert!(
            status.contains("`merge` without the hold prefix"),
            "{status}"
        );
    }

    #[test]
    fn create_gh_issue_labels_schema_accepts_string_or_array() {
        let tool = conductor_tools()
            .into_iter()
            .find(|t| t.name == "conductor_create_gh_issue")
            .unwrap();
        let any_of = &tool.input_schema["properties"]["labels"]["anyOf"];
        assert_eq!(any_of[0]["type"], "string");
        assert_eq!(any_of[1]["type"], "array");
        assert_eq!(any_of[1]["items"]["type"], "string");
    }

    fn text_of(r: &CallToolResult) -> String {
        r.content[0]
            .as_text()
            .map(|t| t.text.clone())
            .unwrap_or_default()
    }

    #[test]
    fn every_tool_rejects_unknown_argument() {
        let (_f, conductor) = make_test_conductor();
        let mut args = serde_json::Map::new();
        args.insert("definitely_not_an_arg".into(), json!("x"));
        for tool in conductor_tools() {
            let result = dispatch_tool(&conductor, &tool.name, &args, None);
            assert_eq!(result.is_error, Some(true), "{}", tool.name);
            let text = text_of(&result);
            assert!(
                text.contains("unknown argument \"definitely_not_an_arg\""),
                "{}: {text}",
                tool.name
            );
            assert!(text.contains(&*tool.name), "{text}");
            let props = tool.input_schema["properties"].as_object().unwrap();
            for key in props.keys() {
                assert!(
                    text.contains(key.as_str()),
                    "{}: {key} missing: {text}",
                    tool.name
                );
            }
        }
    }

    #[test]
    fn create_worktree_from_is_rejected_with_suggestion() {
        let (_f, conductor) = make_test_conductor();
        let mut args = serde_json::Map::new();
        args.insert("repo".into(), json!("test-repo"));
        args.insert("name".into(), json!("feat-x"));
        args.insert("from".into(), json!("release/0.2.0"));
        let result = dispatch_tool(&conductor, "conductor_create_worktree", &args, None);
        assert_eq!(result.is_error, Some(true));
        let text = text_of(&result);
        assert!(text.contains("unknown argument \"from\""), "{text}");
        assert!(
            text.contains("valid: force, from_branch, name, repo, ticket_id"),
            "{text}"
        );
        assert!(text.contains("did you mean \"from_branch\"?"), "{text}");
        let count: i64 = conductor
            .conn
            .query_row("SELECT COUNT(*) FROM worktrees", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn create_worktree_refuses_a_slash_and_suggests_a_name() {
        let (_f, conductor) = make_test_conductor();
        let mut args = serde_json::Map::new();
        args.insert("repo".into(), json!("test-repo"));
        args.insert("name".into(), json!("fix/ed-418-foo"));
        let result = dispatch_tool(&conductor, "conductor_create_worktree", &args, None);
        assert_eq!(result.is_error, Some(true));
        let text = text_of(&result);
        assert!(text.contains("use \"fix-ed-418-foo\""), "{text}");
        let count: i64 = conductor
            .conn
            .query_row("SELECT COUNT(*) FROM worktrees", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn known_arguments_pass_the_check() {
        let (_f, conductor) = make_test_conductor();
        let mut args = serde_json::Map::new();
        args.insert("repo".into(), json!("nope"));
        let result = dispatch_tool(&conductor, "conductor_list_worktrees", &args, None);
        assert!(!text_of(&result).contains("unknown argument"));
    }

    #[test]
    fn no_property_tool_reports_none_valid() {
        let (_f, conductor) = make_test_conductor();
        let mut args = serde_json::Map::new();
        args.insert("x".into(), json!(1));
        let result = dispatch_tool(&conductor, "conductor_list_repos", &args, None);
        assert_eq!(result.is_error, Some(true));
        assert!(text_of(&result).contains("valid: (none)"));
    }

    #[test]
    fn multiple_unknown_keys_are_all_named() {
        let (_f, conductor) = make_test_conductor();
        let mut args = serde_json::Map::new();
        args.insert("repo".into(), json!("r"));
        args.insert("zeta".into(), json!(1));
        args.insert("alpha".into(), json!(1));
        let result = dispatch_tool(&conductor, "conductor_list_worktrees", &args, None);
        let text = text_of(&result);
        assert!(
            text.contains("unknown arguments \"alpha\", \"zeta\""),
            "{text}"
        );
    }

    #[test]
    fn every_schema_forbids_additional_properties() {
        for tool in conductor_tools() {
            assert_eq!(
                tool.input_schema["additionalProperties"],
                json!(false),
                "{}",
                tool.name
            );
        }
        let run = conductor_tools()
            .into_iter()
            .find(|t| t.name == "conductor_run_workflow")
            .unwrap();
        assert_eq!(
            run.input_schema["properties"]["inputs"]["additionalProperties"],
            json!({ "type": "string" })
        );
    }

    fn empty_args() -> serde_json::Map<String, Value> {
        serde_json::Map::new()
    }

    #[test]
    fn test_dispatch_unknown_tool() {
        let (_f, conductor) = make_test_conductor();
        let result = dispatch_tool(&conductor, "conductor_nonexistent", &empty_args(), None);
        assert_eq!(
            result.is_error,
            Some(true),
            "unknown tool should return is_error=true"
        );
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(text.contains("Unknown tool"), "got: {text}");
    }

    /// Agents' questions were removed (#4829): the tool that answered them is an unknown tool,
    /// and no tool's description names it. Spelled in pieces so a search for it finds no code.
    #[test]
    fn the_tool_that_answered_agents_questions_is_gone() {
        let gone = concat!("conductor_submit", "_agent_feedback");
        for tool in conductor_tools() {
            assert_ne!(tool.name, gone);
            let description = tool.description.as_deref().unwrap_or_default();
            assert!(!description.contains(gone), "{}: {description}", tool.name);
        }
        assert!(!READ_ONLY_TOOLS
            .iter()
            .chain(OTHER_TOOLS)
            .any(|t| *t == gone));
        let (_f, conductor) = make_test_conductor();
        let result = dispatch_tool(&conductor, gone, &empty_args(), None);
        assert_eq!(result.is_error, Some(true));
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.as_str())
            .unwrap_or("");
        assert!(text.contains("Unknown tool"), "got: {text}");
    }

    #[test]
    fn test_every_tool_is_classified_exactly_once() {
        let mut registered: Vec<String> = conductor_tools()
            .iter()
            .map(|t| t.name.to_string())
            .collect();
        let mut classified: Vec<String> = READ_ONLY_TOOLS
            .iter()
            .chain(OTHER_TOOLS)
            .map(|s| s.to_string())
            .collect();
        registered.sort();
        classified.sort();
        assert_eq!(
            registered, classified,
            "every registered tool must be listed once in READ_ONLY_TOOLS or OTHER_TOOLS"
        );
    }
}
