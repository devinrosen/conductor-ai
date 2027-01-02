//! The registry of every event a `[[notify.hooks]]` entry can match.
//!
//! One table ([`EVENTS`]) feeds `conductor notify events`, the generated block in
//! `docs/notification-hooks.md`, the synthetic test events and
//! the config-load warning for an `on` arm that matches nothing. Drift tests in
//! `notify/tests.rs` build every event through the real producers and compare the kind and
//! field keys with this table, so a new event or field can't ship unlisted.

use serde::Serialize;

pub const WORKFLOW_RUN_COMPLETED: &str = "workflow_run.completed";
pub const WORKFLOW_RUN_FAILED: &str = "workflow_run.failed";
pub const WORKFLOW_RUN_STOPPED: &str = "workflow_run.stopped";
pub const WORKFLOW_RUN_ORPHAN_RESUMED: &str = "workflow_run.orphan_resumed";
pub const WORKFLOW_RUN_REAPED: &str = "workflow_run.reaped";
pub const WORKFLOW_RUN_COST_SPIKE: &str = "workflow_run.cost_spike";
pub const WORKFLOW_RUN_DURATION_SPIKE: &str = "workflow_run.duration_spike";
pub const AGENT_RUN_COMPLETED: &str = "agent_run.completed";
pub const AGENT_RUN_FAILED: &str = "agent_run.failed";
pub const AGENT_RUN_STUCK_SIGN: &str = "agent_run.stuck_sign";
pub const GATE_WAITING: &str = "gate.waiting";
pub const GATE_PENDING_TOO_LONG: &str = "gate.pending_too_long";
pub const FEEDBACK_REQUESTED: &str = "feedback.requested";
pub const SESSION_IDLE: &str = "session.idle";
pub const WORKTREE_CREATED: &str = "worktree.created";
pub const WORKTREE_REMOVED: &str = "worktree.removed";
pub const SERVER_KEY_CREATED: &str = "server_key.created";
pub const QUEUE_ITEM_PARKED: &str = "queue.item_parked";
pub const QUEUE_EMPTY: &str = "queue.empty";
pub const QUEUE_ITEMS_NOT_READY: &str = "queue.items_not_ready";
pub const QUEUE_DISK_HOLD: &str = "queue.disk_hold";
pub const QUEUE_BRANCH_SUITES_FAILED: &str = "queue.branch_suites_failed";
pub const QUEUE_RELEASE_READY: &str = "queue.release_ready";
pub const QUEUE_RELEASE_STARTED: &str = "queue.release_started";
pub const QUEUE_NEEDS_CONDUCTOR: &str = "queue.needs_conductor";
pub const POOL_GRANTED: &str = "pool.granted";
pub const POOL_WAITING: &str = "pool.waiting";
pub const RUN_SUSPENDED: &str = "run.suspended";
pub const RUN_RESUMED: &str = "run.resumed";
pub const CONDUCTOR_IDLE: &str = "conductor.idle";
pub const CONDUCTOR_BUSY: &str = "conductor.busy";
pub const NEEDS_YOU_WAITING: &str = "needs_you.waiting";
pub const NEEDS_YOU_DONE: &str = "needs_you.done";

/// One field of an event, exposed to shell hooks as `RUNKON_NOTIFY_FIELD_<UPPER_NAME>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventField {
    pub name: &'static str,
    pub description: &'static str,
    /// `false` when a variant or condition can leave the field out (the description says which).
    pub always: bool,
}

/// An event a hook can match.
#[derive(Debug, Clone, Copy)]
pub struct EventSpec {
    pub name: &'static str,
    /// One line: what fires it.
    pub description: &'static str,
    /// A `workflow_run.*` event.
    pub is_workflow: bool,
    pub fields: &'static [EventField],
}

impl EventSpec {
    /// True when the event carries `is_root`, which `:root` filters on.
    pub fn supports_root(&self) -> bool {
        self.fields.iter().any(|f| f.name == "is_root")
    }

    /// True when a hook needs a threshold for this event (`threshold_multiple` or
    /// `gate_pending_ms`). Derived from [`Self::threshold_setting`] so the two can't disagree.
    pub fn needs_threshold(&self) -> bool {
        self.threshold_setting().is_some()
    }

    /// The threshold setting a hook needs for this event, if any.
    pub fn threshold_setting(&self) -> Option<&'static str> {
        match self.name {
            WORKFLOW_RUN_COST_SPIKE | WORKFLOW_RUN_DURATION_SPIKE => Some("threshold_multiple"),
            GATE_PENDING_TOO_LONG => Some("gate_pending_ms"),
            _ => None,
        }
    }
}

const fn f(name: &'static str, description: &'static str) -> EventField {
    EventField {
        name,
        description,
        always: true,
    }
}

const fn maybe(name: &'static str, description: &'static str) -> EventField {
    EventField {
        name,
        description,
        always: false,
    }
}

const RUN_ID_WORKFLOW: EventField = f("run_id", "Workflow run ID");
const RUN_ID_AGENT: EventField = f("run_id", "Agent run ID");
const WORKFLOW_NAME: EventField = f("workflow_name", "Workflow name");
const PARENT_RUN_ID: EventField = f(
    "parent_workflow_run_id",
    "Parent workflow run ID; empty for root runs",
);
const REPO_SLUG: EventField = f("repo_slug", "Repository slug");
const BRANCH: EventField = f("branch", "Branch name");
const DURATION_MS: EventField = f("duration_ms", "Run duration in ms; empty when unknown");
const TICKET_URL: EventField = f("ticket_url", "Linked ticket URL; empty when none");
const URL: EventField = f(
    "url",
    "Deep link under `[notifications] web_url`; empty when that is not set",
);
const TIMESTAMP: EventField = f("timestamp", "RFC 3339 time the event was built");
const IS_ROOT: EventField = f("is_root", "`true` when the run has no parent, else `false`");
const MULTIPLE: EventField = f("multiple", "Multiple over the baseline, e.g. `3.5`");
const STEP_NAME_GATE: EventField = f("step_name", "Gate step name");
const PROMPT_PREVIEW: EventField = f("prompt_preview", "First ~100 chars of the prompt");

const WORKFLOW_COMPLETED_FIELDS: &[EventField] = &[
    RUN_ID_WORKFLOW,
    WORKFLOW_NAME,
    PARENT_RUN_ID,
    REPO_SLUG,
    BRANCH,
    DURATION_MS,
    TICKET_URL,
    URL,
    TIMESTAMP,
    IS_ROOT,
];

const WORKFLOW_FAILED_FIELDS: &[EventField] = &[
    RUN_ID_WORKFLOW,
    WORKFLOW_NAME,
    PARENT_RUN_ID,
    REPO_SLUG,
    BRANCH,
    DURATION_MS,
    TICKET_URL,
    URL,
    TIMESTAMP,
    IS_ROOT,
    maybe(
        "cause",
        "Nested failing step, e.g. `workflow:review-pr \u{203a} submit-review: exited 1`; set only when one was found",
    ),
    maybe(
        "error",
        "Error message, ending with ` \u{2014} cause: <cause>` when a cause was found; set only when there is an error or cause",
    ),
];

const WORKFLOW_STOPPED_FIELDS: &[EventField] = &[
    RUN_ID_WORKFLOW,
    WORKFLOW_NAME,
    PARENT_RUN_ID,
    REPO_SLUG,
    BRANCH,
    DURATION_MS,
    TICKET_URL,
    URL,
    TIMESTAMP,
    IS_ROOT,
    f(
        "reason",
        "Why the run stopped, e.g. `not merged: required check failing: Test` or `rejected at confirm: <feedback>`",
    ),
];

const ORPHAN_RESUMED_FIELDS: &[EventField] = &[
    f("run_id", "First resumed workflow run ID"),
    WORKFLOW_NAME,
    REPO_SLUG,
    BRANCH,
    TIMESTAMP,
];

const REAPED_FIELDS: &[EventField] = &[
    RUN_ID_WORKFLOW,
    WORKFLOW_NAME,
    REPO_SLUG,
    BRANCH,
    f("error", "Why the run could not be resumed"),
    TIMESTAMP,
];

/// Declares a spike event's field list: the fields `spike_event` in
/// `anomalies.rs` always sets, followed by the event's own extras. A macro
/// because `const` slices cannot be concatenated.
macro_rules! spike_fields {
    ($($extra:expr),* $(,)?) => {
        &[
            RUN_ID_WORKFLOW,
            WORKFLOW_NAME,
            PARENT_RUN_ID,
            REPO_SLUG,
            BRANCH,
            DURATION_MS,
            URL,
            TIMESTAMP,
            MULTIPLE,
            IS_ROOT,
            $($extra),*
        ]
    };
}

const COST_SPIKE_FIELDS: &[EventField] = spike_fields![f("cost_usd", "Run cost in USD")];

const DURATION_SPIKE_FIELDS: &[EventField] = spike_fields![];

const AGENT_COMPLETED_FIELDS: &[EventField] = &[
    RUN_ID_AGENT,
    REPO_SLUG,
    BRANCH,
    DURATION_MS,
    TICKET_URL,
    TIMESTAMP,
];

const AGENT_FAILED_FIELDS: &[EventField] = &[
    RUN_ID_AGENT,
    REPO_SLUG,
    BRANCH,
    DURATION_MS,
    TICKET_URL,
    TIMESTAMP,
    maybe("error", "Error message; set only when the run recorded one"),
];

const AGENT_STUCK_SIGN_FIELDS: &[EventField] = &[
    f("run_id", "The step's agent run ID; empty when unknown"),
    f(
        "workflow_run_id",
        "The run that has the step (a child run's, maybe)",
    ),
    WORKFLOW_NAME,
    f("step_name", "The agent step's name"),
    f("sign", "The sign: `no_change`"),
    f(
        "detail",
        "What was seen, e.g. `no change to the worktree in 20 turns (turns 1–20)`",
    ),
    f("turn", "The agent's turn when it was seen"),
    REPO_SLUG,
    BRANCH,
    URL,
    TIMESTAMP,
];

const GATE_WAITING_FIELDS: &[EventField] = &[
    f(
        "run_id",
        "Workflow step ID for a single gate, workflow run ID for a grouped notification",
    ),
    f(
        "workflow_run_id",
        "The run that owns the gate, to answer it with `step_id`",
    ),
    maybe(
        "step_id",
        "The gate's step ID, which an answer has to name; single-gate notifications only",
    ),
    maybe(
        "step_ids",
        "The step IDs of the gates, comma-separated; grouped notifications only",
    ),
    f(
        "step_name",
        "Gate step name, or `<n> gates pending` for a grouped notification (`<n>` is `count`)",
    ),
    maybe(
        "repo_slug",
        "Repository slug; single-gate notifications only",
    ),
    maybe("branch", "Branch name; single-gate notifications only"),
    maybe(
        "ticket_url",
        "Linked ticket URL, empty when none; single-gate notifications only",
    ),
    maybe(
        "gate_prompt",
        "The gate's prompt, cut after 8 KiB; single-gate notifications only, and only when the gate has one",
    ),
    maybe(
        "count",
        "Number of gates this notification announces; grouped notifications only",
    ),
    f(
        "kind",
        "What the person is asked: `plan_decisions`, `review_stopped`, `review_pushback`, `release`, `merge_sign_off`, `merge_check`, `merge_confirm` or `gate`; for a grouped notification, the oldest gate's",
    ),
    f("asks", "One line saying what the person is asked to do"),
    TIMESTAMP,
];

const GATE_PENDING_FIELDS: &[EventField] = &[
    RUN_ID_WORKFLOW,
    f("step_id", "The gate's step ID, which an answer has to name"),
    STEP_NAME_GATE,
    REPO_SLUG,
    BRANCH,
    DURATION_MS,
    URL,
    TIMESTAMP,
    f("pending_ms", "How long the gate has been waiting, in ms"),
];

const FEEDBACK_FIELDS: &[EventField] = &[
    f("run_id", "The session's agent run"),
    f("feedback_id", "Feedback request ID"),
    PROMPT_PREVIEW,
    f("repo_slug", "Repository slug, resolved from the agent run"),
    f("branch", "Branch name; empty for repo-scoped agents"),
    f(
        "worktree_slug",
        "Worktree slug; empty for repo-scoped agents",
    ),
    TIMESTAMP,
];

const SESSION_IDLE_FIELDS: &[EventField] = &[
    f("run_id", "The agent run"),
    f("session_id", "Claude Code session ID; empty when unknown"),
    REPO_SLUG,
    BRANCH,
    f("worktree_slug", "Worktree slug; empty when none"),
    f("prompt_preview", "First ~100 chars of the turn's prompt"),
    f(
        "last_message_preview",
        "First ~100 chars of the last assistant message",
    ),
    f(
        "background_tasks",
        "Background tasks still running at `Stop` (`0` when none)",
    ),
    f(
        "turn_duration_ms",
        "Prompt to `Stop` in ms; empty when unknown",
    ),
    f("idle_since", "RFC 3339 time of the `Stop`"),
    TIMESTAMP,
];

const WORKTREE_CREATED_FIELDS: &[EventField] = &[
    REPO_SLUG,
    f("worktree_slug", "Worktree slug"),
    f("worktree_id", "Conductor worktree ID"),
    BRANCH,
    f("path", "Absolute checkout path"),
    f("base_branch", "Base branch; empty when none"),
    f(
        "pr_number",
        "PR number when created with `--from-pr`; empty otherwise",
    ),
    TIMESTAMP,
];

const QUEUE_ITEM_PARKED_FIELDS: &[EventField] = &[
    REPO_SLUG,
    f("ticket", "The ticket's source ID, e.g. `3496`"),
    TICKET_URL,
    f("pr_number", "The PR's number; empty when not known"),
    f("pr_url", "The PR's URL; empty when not known"),
    f(
        "reason",
        "Why the item failed, needs a sign-off or is already fixed, one line",
    ),
    f(
        "kind",
        "What the item asks of a person, from its person request: `failed`, `merge_sign_off` or `already_fixed`",
    ),
    f(
        "sign_off_needed",
        "`true` when `conductor queue approve` resumes it (the review was a COMMENT), else `false`; `kind` is `merge_sign_off`",
    ),
    f(
        "already_fixed",
        "`true` when the run found the ticket already fixed on the base and a person confirms it (`conductor queue retry --close-as-fixed`), else `false`; `kind` is `already_fixed`",
    ),
    f(
        "merge_run_id",
        "The `verify-and-merge` run that refused; empty when none ran",
    ),
    f(
        "run_id",
        "The run that failed (the ticket run or `verify-and-merge`); empty when none",
    ),
    f("failed_step", "The step the run failed at; empty when not known"),
    f(
        "dependents",
        "Comma-separated `<repo>#<n>` of the items that now wait on it because they depend on it; empty when none",
    ),
    TIMESTAMP,
];

const QUEUE_EMPTY_FIELDS: &[EventField] = &[
    f("merged", "How many items merged"),
    f("closed", "How many items were closed as already fixed"),
    f(
        "parked",
        "How many items failed, need a sign-off, are already fixed (to confirm) or wait on one that does",
    ),
    f("cancelled", "How many items were cancelled"),
    f(
        "parked_tickets",
        "Comma-separated `<repo>#<n>` of the items `parked` counts; empty when none",
    ),
    TIMESTAMP,
];

const QUEUE_ITEMS_NOT_READY_FIELDS: &[EventField] = &[
    f(
        "count",
        "How many queued tickets the check held as not ready",
    ),
    f(
        "tickets",
        "Comma-separated `<repo>#<n>` of the held tickets",
    ),
    f(
        "ticket_urls",
        "Space-separated URLs of the held tickets, in the order of `tickets`",
    ),
    TIMESTAMP,
];

const QUEUE_DISK_HOLD_FIELDS: &[EventField] = &[
    f(
        "path",
        "The folder whose file system is short of space: `[general] workspace_root` or the temp folder",
    ),
    f("free_gb", "The free space on it, in GB, to one decimal"),
    f("min_free_gb", "The limit, `[queue] min_free_disk_gb`"),
    f("since", "RFC 3339 time the hold began"),
    TIMESTAMP,
];
const QUEUE_BRANCH_SUITES_FAILED_FIELDS: &[EventField] = &[
    f("repo_slug", "Repository slug"),
    f("base_branch", "The base branch whose merges the queue holds"),
    f("sha", "The commit the device suites failed on, twice"),
    f(
        "failing_tests",
        "The failing checks and tests, comma-separated; empty when the run named none",
    ),
    f(
        "merged_prs",
        "The PRs the queue merged into the base since the last good commit, comma-separated (`#12,#13`)",
    ),
    f("run_id", "The run that failed the second time"),
    TIMESTAMP,
];
const QUEUE_RELEASE_READY_FIELDS: &[EventField] = &[
    f("repo_slug", "Repository slug"),
    f("version", "The release, such as `0.30.0`"),
    f(
        "milestone_url",
        "The GitHub milestone's issues; empty for a repo without a milestone",
    ),
    f("merged", "How many queue items for its branch merged"),
    TIMESTAMP,
];

const QUEUE_RELEASE_STARTED_FIELDS: &[EventField] = &[
    f("repo_slug", "Repository slug"),
    f("version", "The release that shipped"),
    f(
        "branch",
        "The next release's branch, which its items now start from",
    ),
    f(
        "open_issues",
        "The shipped milestone's issues that were still open, `#n title`, separated by `; `",
    ),
    TIMESTAMP,
];

const QUEUE_NEEDS_CONDUCTOR_FIELDS: &[EventField] = &[
    f("repo_slug", "Repository slug"),
    f("base_branch", "The branch whose items wait"),
    f("base_version", "The pipeline base that branch pins"),
    f("min_conductor", "The conductor that base needs: install it"),
    f("build", "The conductor the queue runner is"),
    f(
        "items",
        "Comma-separated `<repo>#<n>` of the items that wait",
    ),
    TIMESTAMP,
];

const POOL_REPO_SLUG: EventField = f(
    "repo_slug",
    "Repository slug of the queue item; empty when the run isn't one's",
);
const POOL_TICKET: EventField = f(
    "ticket",
    "The queue item's ticket number; empty when the run isn't one's",
);

const POOL_FIELDS: &[EventField] = &[
    POOL_REPO_SLUG,
    POOL_TICKET,
    f("pool", "The pool, such as `agent` or `merge:<repo>/<base>`"),
    f(
        "run_id",
        "The run that takes the place; empty for a queue item that starts a phase",
    ),
    f(
        "step",
        "The run's step that needs the place; empty with `run_id`",
    ),
    TIMESTAMP,
];

const RUN_SUSPENDED_FIELDS: &[EventField] = &[
    POOL_REPO_SLUG,
    POOL_TICKET,
    f("pool", "The pool the run waits for a place in"),
    RUN_ID_WORKFLOW,
    f("step", "The step that needs the place"),
    TIMESTAMP,
];

const RUN_RESUMED_FIELDS: &[EventField] = &[
    POOL_REPO_SLUG,
    POOL_TICKET,
    f("pool", "The pool that gave the run a place; empty for another reason"),
    RUN_ID_WORKFLOW,
    f("step", "The step a retry resumes it from; empty when none was named"),
    f(
        "reason",
        "`granted` (it got its place), `died` (its engine had died) or `retried` (a person retried it)",
    ),
    TIMESTAMP,
];

const CONDUCTOR_IDLE_FIELDS: &[EventField] = &[
    f(
        "reason",
        "Why conductor is idle: `needs_you`, `queue_done`, `usage_limit`, `runner_stopped` or `nothing_to_do`",
    ),
    f("title", "The notification's title, e.g. `Idle · needs you`"),
    f("body", "The notification's text: what waits, in one line"),
    f(
        "url",
        "The request's ticket for `needs_you`, else `[notifications] web_url`; empty when neither",
    ),
    f(
        "since",
        "RFC 3339 time the idle spell began, the same for the whole spell",
    ),
    maybe(
        "request_kind",
        "`needs_you`: the request's kind, as `GET /api/needs-you` gives it, e.g. `failed`",
    ),
    maybe(
        "subject",
        "`needs_you`: what the request is about, `<repo>#<n>` or a run ID",
    ),
    maybe(
        "ticket_url",
        "`needs_you`: the request's ticket URL; empty when none",
    ),
    maybe("asks", "`needs_you`: what the person is asked to do, one line"),
    maybe(
        "waiting",
        "`needs_you`: how many other queue items wait on the request's item",
    ),
    maybe(
        "run_id",
        "`needs_you`: the run that asks; empty when none",
    ),
    maybe(
        "request",
        "`needs_you`: the request's key, the `key` of its `needs_you.waiting`",
    ),
    maybe(
        "milestone",
        "`queue_done`: the release the items were for, e.g. `1.4.0`; not set when they had none or several",
    ),
    maybe(
        "merged",
        "`queue_done`: how many items merged or were closed as already fixed",
    ),
    maybe(
        "failed",
        "`queue_done`: how many items failed, are parked or were cancelled",
    ),
    maybe(
        "resets_at",
        "`usage_limit`: RFC 3339 time the usage window resets and work resumes",
    ),
    maybe(
        "stop_reason",
        "`runner_stopped`: why no runner serves the queue: the runner's last error, or that the queue was stopped or paused",
    ),
    TIMESTAMP,
];

const CONDUCTOR_BUSY_FIELDS: &[EventField] = &[
    f("since", "RFC 3339 time the idle spell that ended began"),
    f("duration_ms", "How long the idle spell lasted, in ms"),
    TIMESTAMP,
];

/// The fields both `needs_you.*` events have, then `$extra`, then `timestamp`.
macro_rules! needs_you_fields {
    ($($extra:expr),*) => {
        &[
        f(
            "kind",
            "The request's kind, as `GET /api/needs-you` gives it, e.g. `failed` or `plan_decisions`; `summary` for the notice at the end of a mode with `notify = none`",
        ),
        f(
            "label",
            "What the request is about: `<repo>#<n>`, else the run that asks, else its subject's ID; for `summary`, how many requests",
        ),
        maybe("repo", "The repo's slug, when the request has one"),
        maybe(
            "repo_slug",
            "The same as `repo`; a repo's trusted hooks match on it",
        ),
        maybe(
            "ticket",
            "The ticket's number or key, when the request has one",
        ),
        maybe("run_id", "The run that asks, when there is one"),
        maybe("gate_step_id", "The gate's step, when a gate asks"),
        f(
            "title",
            "The notification's title, e.g. `Needs you · Failed: alpha#12`",
        ),
        f(
            "body",
            "The notification's text: what the person is asked to do",
        ),
        f(
            "url",
            "The request's ticket, else `[notifications] web_url`; empty when neither",
        ),
        f(
            "left_by_agent",
            "`true` when an agent watched the request and gave it back (`queue wait --ignore`) or ran out of `[queue] agent_minutes`, else `false`",
        ),
        f(
            "key",
            "The request's key, the same in both events: made of its gate's step, else the agent run that asks, else its subject and kind",
        ),
            $($extra,)*
            TIMESTAMP,
        ]
    };
}

const NEEDS_YOU_WAITING_FIELDS: &[EventField] =
    needs_you_fields!(maybe("count", "`summary`: how many requests wait"));

const NEEDS_YOU_DONE_FIELDS: &[EventField] =
    needs_you_fields!(f("waiting_at", "RFC 3339 time the request was told of"));

const WORKTREE_REMOVED_FIELDS: &[EventField] = &[
    REPO_SLUG,
    f("worktree_slug", "Worktree slug"),
    f("worktree_id", "Conductor worktree ID"),
    BRANCH,
    f(
        "path",
        "Absolute checkout path; still set after the folder is gone",
    ),
    f("base_branch", "Base branch; empty when none"),
    f(
        "pr_number",
        "Merged PR number when known (cleanup and ticket sync); empty otherwise",
    ),
    f(
        "reason",
        "`merged`, `abandoned` or `deleted` (record purged without an earlier removal event)",
    ),
    TIMESTAMP,
];

const SERVER_KEY_CREATED_FIELDS: &[EventField] = &[
    f(
        "key_id",
        "The key's ID, as `conductor server key list` shows it",
    ),
    f("key_name", "The key's name"),
    f("key_role", "`person`; a machine key sends no event"),
    f(
        "timestamp",
        "RFC 3339 time the key was made, its `created_at`",
    ),
];

/// Every event `[[notify.hooks]]` can match, in display order.
pub const EVENTS: &[EventSpec] = &[
    EventSpec {
        name: WORKFLOW_RUN_COMPLETED,
        description: "A workflow run finished successfully",
        is_workflow: true,
        fields: WORKFLOW_COMPLETED_FIELDS,
    },
    EventSpec {
        name: WORKFLOW_RUN_FAILED,
        description: "A workflow run failed",
        is_workflow: true,
        fields: WORKFLOW_FAILED_FIELDS,
    },
    EventSpec {
        name: WORKFLOW_RUN_STOPPED,
        description:
            "A workflow run stopped on purpose (a script's FLOW_STOP: refusal, a stop statement, a stopped child or a rejected gate), with its reason",
        is_workflow: true,
        fields: WORKFLOW_STOPPED_FIELDS,
    },
    EventSpec {
        name: WORKFLOW_RUN_REAPED,
        description: "A stuck workflow run was reaped and could not be auto-resumed; not fired since 0.35.0",
        is_workflow: true,
        fields: REAPED_FIELDS,
    },
    EventSpec {
        name: WORKFLOW_RUN_ORPHAN_RESUMED,
        description: "Orphaned or stuck workflow runs were automatically resumed on startup; not fired since 0.35.0",
        is_workflow: true,
        fields: ORPHAN_RESUMED_FIELDS,
    },
    EventSpec {
        name: WORKFLOW_RUN_COST_SPIKE,
        description: "A completed workflow run cost a multiple of its baseline",
        is_workflow: true,
        fields: COST_SPIKE_FIELDS,
    },
    EventSpec {
        name: WORKFLOW_RUN_DURATION_SPIKE,
        description: "A completed workflow run took a multiple of its baseline duration",
        is_workflow: true,
        fields: DURATION_SPIKE_FIELDS,
    },
    EventSpec {
        name: AGENT_RUN_COMPLETED,
        description:
            "A standalone agent run finished successfully (not fired for interactive sessions)",
        is_workflow: false,
        fields: AGENT_COMPLETED_FIELDS,
    },
    EventSpec {
        name: AGENT_RUN_FAILED,
        description: "A standalone agent run failed",
        is_workflow: false,
        fields: AGENT_FAILED_FIELDS,
    },
    EventSpec {
        name: AGENT_RUN_STUCK_SIGN,
        description: "An agent step shows a sign of being stuck, such as no change to its worktree in `[agents] stuck_no_change_turns` turns; once per step and sign, and the agent goes on",
        is_workflow: false,
        fields: AGENT_STUCK_SIGN_FIELDS,
    },
    EventSpec {
        name: GATE_WAITING,
        description: "A workflow gate waits for a person (a plan, review, merge or release gate); `kind` names which. PR checks and approvals don't send it",
        is_workflow: false,
        fields: GATE_WAITING_FIELDS,
    },
    EventSpec {
        name: GATE_PENDING_TOO_LONG,
        description: "A gate has been waiting longer than `gate_pending_ms` (default 30 minutes)",
        is_workflow: false,
        fields: GATE_PENDING_FIELDS,
    },
    EventSpec {
        name: FEEDBACK_REQUESTED,
        description: "A Claude session (RFC 021) waits for a person to allow a tool. Only sessions' permission requests fire it; agents of workflow steps no longer ask (0.56.0, #4829)",
        is_workflow: false,
        fields: FEEDBACK_FIELDS,
    },
    EventSpec {
        name: SESSION_IDLE,
        description: "An interactive session finished a turn and has stayed idle for `delay_secs`",
        is_workflow: false,
        fields: SESSION_IDLE_FIELDS,
    },
    EventSpec {
        name: WORKTREE_CREATED,
        description: "A worktree checkout was created (not fired when an existing checkout is adopted)",
        is_workflow: false,
        fields: WORKTREE_CREATED_FIELDS,
    },
    EventSpec {
        name: WORKTREE_REMOVED,
        description: "A worktree's folder and branch were removed (delete, cleanup, ticket sync or purge); fires once per worktree",
        is_workflow: false,
        fields: WORKTREE_REMOVED_FIELDS,
    },
    EventSpec {
        name: SERVER_KEY_CREATED,
        description: "`conductor server key create` made a `person` key; a `machine` key, and the server's takeover of the old token, send none. It has the key's ID, name and role, never the key",
        is_workflow: false,
        fields: SERVER_KEY_CREATED_FIELDS,
    },
    EventSpec {
        name: QUEUE_ITEM_PARKED,
        description: "A milestone queue item failed, needs a sign-off or is already fixed: its ticket run failed, `verify-and-merge` refused to merge its PR, its review was a COMMENT, or its run found the ticket already fixed on the base",
        is_workflow: false,
        fields: QUEUE_ITEM_PARKED_FIELDS,
    },
    EventSpec {
        name: QUEUE_EMPTY,
        description: "The milestone queue has nothing left to run: every item merged, was closed as already fixed, failed, waits for a sign-off, a confirmation or another item, or was cancelled",
        is_workflow: false,
        fields: QUEUE_EMPTY_FIELDS,
    },
    EventSpec {
        name: QUEUE_ITEMS_NOT_READY,
        description: "The milestone queue checked its new tickets, and some aren't ready: each is held with its questions until it changes or a person starts it anyway (`conductor queue approve`); fires once per set of held tickets",
        is_workflow: false,
        fields: QUEUE_ITEMS_NOT_READY_FIELDS,
    },
    EventSpec {
        name: QUEUE_DISK_HOLD,
        description: "The queue runner holds new work: the file system of the worktrees or of the temp folder has less free space than `[queue] min_free_disk_gb`, so no new ticket run and no new `compute` step starts until there is room; runs in flight go on; fires once per hold",
        is_workflow: false,
        fields: QUEUE_DISK_HOLD_FIELDS,
    },
    EventSpec {
        name: QUEUE_BRANCH_SUITES_FAILED,
        description: "The device suites that `[queue.branch_suites]` runs on a base branch failed twice on the same commit: the queue starts no more merges into that branch until a person runs them again (`conductor queue branch-suites --run`) or accepts the failure (`--accept`); fires once per hold",
        is_workflow: false,
        fields: QUEUE_BRANCH_SUITES_FAILED_FIELDS,
    },
    EventSpec {
        name: QUEUE_RELEASE_READY,
        description: "A release the milestone queue targets is ready to ship: its milestone has no open issue left (for a repo without a milestone, every queue item for its branch merged), even while other items wait in the queue; fires again if an issue is added and closed before it ships",
        is_workflow: false,
        fields: QUEUE_RELEASE_READY_FIELDS,
    },
    EventSpec {
        name: QUEUE_RELEASE_STARTED,
        description: "A release shipped with issues of its milestone still open, and the items queued `--after-release` for it start on the next release's branch anyway: a warning that names the open issues",
        is_workflow: false,
        fields: QUEUE_RELEASE_STARTED_FIELDS,
    },
    EventSpec {
        name: QUEUE_NEEDS_CONDUCTOR,
        description: "Queued items wait because their pipeline base needs a newer conductor than the queue runner: install it, then `conductor queue run`; fires once per version needed and runner build",
        is_workflow: false,
        fields: QUEUE_NEEDS_CONDUCTOR_FIELDS,
    },
    EventSpec {
        name: POOL_GRANTED,
        description: "A queue item or a waiting run got its place in a pool",
        is_workflow: false,
        fields: POOL_FIELDS,
    },
    EventSpec {
        name: POOL_WAITING,
        description: "A queue item or a run joined the line for a full pool",
        is_workflow: false,
        fields: POOL_FIELDS,
    },
    EventSpec {
        name: RUN_SUSPENDED,
        description: "A run stopped its engine to wait for a place in a pool",
        is_workflow: false,
        fields: RUN_SUSPENDED_FIELDS,
    },
    EventSpec {
        name: RUN_RESUMED,
        description: "The queue resumed a run",
        is_workflow: false,
        fields: RUN_RESUMED_FIELDS,
    },
    EventSpec {
        name: CONDUCTOR_IDLE,
        description: "Nothing has run for `[notifications] idle_after_secs` (default 3 minutes): no workflow run does work and no queue item starts one; `reason` says why, the first of something waits on a person, the queue finished, a usage limit, the queue's runner stopped, or nothing to do; fires once per idle spell, and not again when only the reason changes",
        is_workflow: false,
        fields: CONDUCTOR_IDLE_FIELDS,
    },
    EventSpec {
        name: CONDUCTOR_BUSY,
        description: "Work started again after a `conductor.idle`: the idle spell ended; fires once per spell",
        is_workflow: false,
        fields: CONDUCTOR_BUSY_FIELDS,
    },
    EventSpec {
        name: NEEDS_YOU_WAITING,
        description: "A request is the person's to handle and the watch mode's `notify` lets it through (#4473): it isn't in an agent's hands, or `notify` is `all`; fires once per request, also with several conductor processes and after a restart. At the end of a mode with `notify = none`, one fires with `kind` `summary` and the `count` of requests that wait, and none when nothing waits",
        is_workflow: false,
        fields: NEEDS_YOU_WAITING_FIELDS,
    },
    EventSpec {
        name: NEEDS_YOU_DONE,
        description: "A request told of with `needs_you.waiting` was answered or is gone, wherever that happened; fires once, and only after a `needs_you.waiting`, so a client can remove its notification",
        is_workflow: false,
        fields: NEEDS_YOU_DONE_FIELDS,
    },
];

/// Look up an event by exact name.
pub fn event_spec(name: &str) -> Option<&'static EventSpec> {
    EVENTS.iter().find(|e| e.name == name)
}

/// Comma-separated list of every event name, for error and warning messages.
pub fn event_names_csv() -> String {
    EVENTS.iter().map(|e| e.name).collect::<Vec<_>>().join(", ")
}

/// The environment variable a shell hook reads a field from.
pub fn field_env_var(field: &str) -> String {
    format!("RUNKON_NOTIFY_FIELD_{}", field.to_uppercase())
}

/// Whether one arm of an `on` pattern (`*`, `prefix.*`, an exact name, any with a `:root`
/// suffix) matches the event name `kind`. The one matcher dispatch, warnings and the
/// repo-hook skip share.
fn arm_matches(arm: &str, kind: &str) -> bool {
    let pat = arm.strip_suffix(":root").unwrap_or(arm);
    runkon_notify::hooks::on_pattern_matches(pat, kind)
}

/// Whether a comma-separated `on` pattern can match an event named `kind`.
pub fn on_matches_kind(on: &str, kind: &str) -> bool {
    on.split(',')
        .map(str::trim)
        .any(|arm| arm_matches(arm, kind))
}

/// Whether events named `kind` go only to hooks that ask for them by name or prefix. They are
/// frequent and need no action, so a hook with `on = "*"` doesn't get them.
pub fn is_opt_in(kind: &str) -> bool {
    matches!(
        kind,
        POOL_GRANTED | POOL_WAITING | RUN_SUSPENDED | RUN_RESUMED
    )
}

/// Whether a hook with the `on` pattern gets events named `kind`, as far as [`is_opt_in`] says:
/// for such an event, an arm other than a bare `*` must match.
pub fn opts_in(on: &str, kind: &str) -> bool {
    !is_opt_in(kind)
        || on
            .split(',')
            .map(str::trim)
            .filter(|arm| arm.strip_suffix(":root").unwrap_or(arm) != "*")
            .any(|arm| arm_matches(arm, kind))
}

/// The arms of a comma-separated `on` pattern that match no registered event.
///
/// Uses the matcher dispatch uses, so `*`, `prefix.*`, exact names and a `:root` suffix
/// behave the same. An empty `on` is one unmatched (empty) arm.
pub fn unmatched_on_arms(on: &str) -> Vec<String> {
    on.split(',')
        .map(str::trim)
        .filter(|arm| !EVENTS.iter().any(|e| arm_matches(arm, e.name)))
        .map(str::to_string)
        .collect()
}

fn event_notes(e: &EventSpec) -> Vec<String> {
    let mut notes = Vec::new();
    if e.supports_root() {
        notes.push("supports `:root`".to_string());
    }
    if let Some(setting) = e.threshold_setting() {
        notes.push(format!("needs `{setting}` on the hook"));
    }
    if is_opt_in(e.name) {
        notes.push("not sent to a hook with `on = \"*\"`".to_string());
    }
    notes
}

/// Plain-text listing for `conductor notify events`.
pub fn events_text() -> String {
    let mut out = String::new();
    for e in EVENTS {
        let notes = event_notes(e);
        let notes = if notes.is_empty() {
            String::new()
        } else {
            format!(" ({})", notes.join("; ").replace('`', ""))
        };
        out.push_str(&format!("{} \u{2014} {}{}\n", e.name, e.description, notes));
        let width = e
            .fields
            .iter()
            .map(|fl| field_env_var(fl.name).len())
            .max()
            .unwrap_or(0);
        for fl in e.fields {
            let marker = if fl.always { "" } else { " (conditional)" };
            out.push_str(&format!(
                "  {:<width$}  {}{}\n",
                field_env_var(fl.name),
                fl.description,
                marker,
                width = width
            ));
        }
        out.push('\n');
    }
    out.push_str(
        "Every event also sets RUNKON_NOTIFY_KIND, RUNKON_NOTIFY_TITLE, RUNKON_NOTIFY_BODY and\n\
         RUNKON_NOTIFY_SEVERITY. HTTP hooks get the same data as a JSON body with a `fields` map.\n\
         `on` takes a comma-separated list of names, `prefix.*` globs or `*`.\n",
    );
    out
}

/// Serialisable view of the registry for `conductor notify events --json`.
#[derive(Debug, Serialize)]
pub struct EventJson {
    pub name: &'static str,
    pub description: &'static str,
    pub workflow_event: bool,
    pub supports_root: bool,
    pub needs_threshold: bool,
    pub threshold_setting: Option<&'static str>,
    pub fields: Vec<FieldJson>,
}

#[derive(Debug, Serialize)]
pub struct FieldJson {
    pub name: &'static str,
    pub env: String,
    pub description: &'static str,
    pub always: bool,
}

/// The registry as a JSON-serialisable list.
pub fn events_json() -> Vec<EventJson> {
    EVENTS
        .iter()
        .map(|e| EventJson {
            name: e.name,
            description: e.description,
            workflow_event: e.is_workflow,
            supports_root: e.supports_root(),
            needs_threshold: e.needs_threshold(),
            threshold_setting: e.threshold_setting(),
            fields: e
                .fields
                .iter()
                .map(|fl| FieldJson {
                    name: fl.name,
                    env: field_env_var(fl.name),
                    description: fl.description,
                    always: fl.always,
                })
                .collect(),
        })
        .collect()
}

/// Marker lines around the generated block in `docs/notification-hooks.md`.
pub const DOCS_BEGIN_MARKER: &str = "<!-- BEGIN GENERATED: notify-events -->";
pub const DOCS_END_MARKER: &str = "<!-- END GENERATED: notify-events -->";

/// The generated per-event field reference for `docs/notification-hooks.md`
/// (the text between the markers, without them).
pub fn events_markdown() -> String {
    let mut out = String::new();
    for e in EVENTS {
        out.push_str(&format!("#### `{}`\n\n{}.", e.name, e.description));
        let notes = event_notes(e);
        if !notes.is_empty() {
            out.push_str(&format!(" ({})", notes.join("; ")));
        }
        out.push_str("\n\n| Variable | Always set | Description |\n|---|---|---|\n");
        for fl in e.fields {
            out.push_str(&format!(
                "| `{}` | {} | {} |\n",
                field_env_var(fl.name),
                if fl.always { "yes" } else { "no" },
                fl.description
            ));
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_names_are_unique_and_fields_are_unique_per_event() {
        for (i, e) in EVENTS.iter().enumerate() {
            assert!(
                EVENTS[i + 1..].iter().all(|o| o.name != e.name),
                "{}",
                e.name
            );
            for (j, fl) in e.fields.iter().enumerate() {
                assert!(
                    e.fields[j + 1..].iter().all(|o| o.name != fl.name),
                    "{}.{}",
                    e.name,
                    fl.name
                );
            }
        }
    }

    #[test]
    fn stale_is_not_an_event() {
        assert!(event_spec("workflow_run.stale").is_none());
    }

    #[test]
    fn field_env_var_uppercases() {
        assert_eq!(field_env_var("step_name"), "RUNKON_NOTIFY_FIELD_STEP_NAME");
    }

    #[test]
    fn unmatched_on_arms_cases() {
        assert!(unmatched_on_arms("*").is_empty());
        assert!(unmatched_on_arms("workflow_run.*").is_empty());
        assert!(unmatched_on_arms("gate.waiting").is_empty());
        assert!(unmatched_on_arms("workflow_run.completed:root").is_empty());
        assert_eq!(
            unmatched_on_arms("gate.waiting, bogus.thing"),
            vec!["bogus.thing".to_string()]
        );
        assert_eq!(unmatched_on_arms("pr.*"), vec!["pr.*".to_string()]);
        assert!(unmatched_on_arms("worktree.*").is_empty());
        assert_eq!(
            unmatched_on_arms("workflow_run.stale"),
            vec!["workflow_run.stale".to_string()]
        );
        assert_eq!(unmatched_on_arms(""), vec![String::new()]);
    }

    #[test]
    fn text_and_json_list_every_event_and_field() {
        let text = events_text();
        let json = serde_json::to_value(events_json()).unwrap();
        let arr = json.as_array().unwrap();
        assert_eq!(arr.len(), EVENTS.len());
        for (e, j) in EVENTS.iter().zip(arr) {
            assert_eq!(j["name"], e.name);
            assert!(text.contains(e.name));
            assert_eq!(j["fields"].as_array().unwrap().len(), e.fields.len());
            for fl in e.fields {
                assert!(text.contains(&field_env_var(fl.name)));
            }
        }
        assert!(text.contains("RUNKON_NOTIFY_KIND"));
    }

    #[test]
    fn docs_event_table_matches_registry() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../docs/notification-hooks.md");
        let doc = std::fs::read_to_string(path).expect("read docs/notification-hooks.md");
        let begin = doc
            .find(DOCS_BEGIN_MARKER)
            .unwrap_or_else(|| panic!("missing {DOCS_BEGIN_MARKER} in docs/notification-hooks.md"));
        let end = doc
            .find(DOCS_END_MARKER)
            .unwrap_or_else(|| panic!("missing {DOCS_END_MARKER} in docs/notification-hooks.md"));
        let block = doc[begin + DOCS_BEGIN_MARKER.len()..end].trim_start_matches('\n');
        let expected = events_markdown();
        assert_eq!(
            block, expected,
            "docs/notification-hooks.md is out of date. Replace the text between the markers \
             with:\n\n{expected}"
        );
    }
}
