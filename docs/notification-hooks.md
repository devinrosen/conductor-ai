# Notification Hooks — Architecture Reference

> Source files: `conductor-base/src/notify_catalog.rs`, `conductor-core/src/notify/event.rs`, `conductor-core/src/notify/dedup.rs`, `conductor-core/src/notify/runs.rs`, `conductor-core/src/notify/anomalies.rs`, `conductor-core/src/notify/gates.rs`, `conductor-core/src/notify/pending.rs`, `conductor-core/src/notify/server_key.rs`

This document covers the full conductor notification system: every event type and what fires it, which binaries participate, the dispatch pipeline from event construction to hook execution, filter resolution logic, and the DB table involved.

Conductor's notification dispatch is powered by the [`runkon-notify`](https://crates.io/crates/runkon-notify) crate. All in-tree notification code has been removed in favour of the upstream library.

---

## Diagram 1 — Event type taxonomy

All event kinds, grouped by domain. Events are `runkon_notify::Event` envelopes — a plain struct with `kind`, `title`, `body`, `severity`, and a `fields: HashMap<String, String>`. There is no longer a `NotificationEvent` enum in conductor-core.

```mermaid
flowchart TD
    subgraph WF["workflow_run domain"]
        WRC["workflow_run.completed"]
        WRF["workflow_run.failed"]
        WRS["workflow_run.stopped"]
        WRO["workflow_run.orphan_resumed"]
        WRR["workflow_run.reaped"]
        WCS["workflow_run.cost_spike"]
        WDS["workflow_run.duration_spike"]
    end

    subgraph AG["agent_run domain"]
        ARC["agent_run.completed"]
        ARF["agent_run.failed"]
        ARS["agent_run.stuck_sign"]
    end

    subgraph GT["gate domain"]
        GW["gate.waiting"]
        GPT["gate.pending_too_long"]
    end

    subgraph FB["feedback domain"]
        FR["feedback.requested"]
    end

    subgraph SS["session domain"]
        SI["session.idle"]
    end

    subgraph WT["worktree domain"]
        WTC["worktree.created"]
        WTR["worktree.removed"]
    end

    subgraph SK["server_key domain"]
        SKC["server_key.created"]
    end

    subgraph QU["queue domain"]
        QIP["queue.item_parked"]
        QE["queue.empty"]
        QNR["queue.items_not_ready"]
        QDH["queue.disk_hold"]
        QRL["queue.release_ready / queue.release_started"]
        QNC["queue.needs_conductor"]
        QP["pool.granted / pool.waiting"]
        QR["run.suspended / run.resumed"]
    end

    subgraph CD["conductor domain"]
        CI["conductor.idle / conductor.busy"]
        NY["needs_you.waiting / needs_you.done"]
    end
```

The `EVENTS` registry in `conductor-base/src/notify_catalog.rs` is the single list of events a hook can match, with each event's fields; `conductor notify events` prints it and the field tables below are generated from it. Drift tests build every event through the real producers and fail when a kind or field is missing from the registry. `workflow_run.cost_spike`, `workflow_run.duration_spike` and `gate.pending_too_long` need a threshold field on the hook.

A run that stopped on purpose fires `workflow_run.stopped`, not `workflow_run.failed`. That is a run with status `stopped` (#3747): a script that exited non-zero with a final `FLOW_STOP: <reason>` stderr line, a workflow's `stop "reason"` statement, or a `call workflow` child that stopped; the reason is the run's error. A `failed` run that stopped the older way still maps to it too (#3611): a script of a pipeline base older than 0.28.0 that wrote a final `conductor-stop: <reason>` line, or a gate a person rejected. It is gated by the same failure setting, but a hook that lists only `workflow_run.failed` doesn't see it; list `workflow_run.stopped` too, or use `workflow_run.*`.

---

## Diagram 2 — Binary participation

Which binaries fire which notification functions, which call `HookRunner::fire_with_dedup()` from `runkon-notify`. `PendingNotifier::poll()` is the exception: it claims each item in `notification_log` itself, then calls `HookRunner::fire()` for the ones it won, so one grouped alert can cover several claims.

The notifications about runs, gates and feedback requests fire from the API server's reaper only (`conductor server run`): a machine that runs no server gets none of them.

```mermaid
graph LR
    WEB["conductor server run\n(tokio background task)"]
    CLI["conductor-cli\n(management + worktree commands)"]

    FWN["fire_workflow_notification()"]
    FAN["fire_agent_run_notification()"]
    PNF["PendingNotifier::poll()\nfeedback.requested"]
    PNG["PendingNotifier::poll()\ngate.waiting (single or grouped)"]
    FGPN["fire_gate_pending_too_long_notification()"]
    FSN["fire_spike_notifications()\ncost and duration spikes"]
    FWTC["fire_worktree_created()"]
    FWTR["fire_worktree_removed()"]
    FSKC["fire_server_key_created()"]

    WEB --> FWN
    WEB --> FAN
    WEB --> PNF
    WEB --> PNG
    WEB --> FGPN
    WEB --> FSN

    WEB --> FWTR
    CLI -->|"worktree create"| FWTC
    CLI -->|"worktree delete / cleanup / purge"| FWTR
    CLI -->|"server key create (person)"| FSKC

    CLI -->|"conductor notifications\nlist / test / mark-read"| MGMT["management commands\n(no events fired)"]
```

All fire functions are defined in `conductor-core/src/notify/` and re-exported from `conductor-core/src/notify/mod.rs`.

---

## Diagram 3 — Full dispatch pipeline

The sequence from event construction through dedup and hook execution.

```mermaid
flowchart TD
    A["Caller constructs runkon_notify::Event\n(kind, title, body, severity, fields HashMap)"]
    B["fire_*_notification(config, hooks, params)\nconductor-core/src/notify/runs.rs etc."]
    C{"should_notify(config, succeeded)?\n(legacy on_success/on_failure guard)\nAlways true when no [notifications.workflows] block"}
    D["HookRunner::new(hooks_as_runkon(hooks))\n.with_dedup_store(Arc::new(SqliteDedupStore::default_db()))\n.fire_with_dedup(&event, entity_id, event_type)"]
    E["SqliteDedupStore::try_claim(entity_id, event_type)\nINSERT OR IGNORE INTO notification_log\n(entity_id, event_type, fired_at)"]
    F{"rows_inserted == 1?"}
    G["return — already claimed\n(cross-process dedup)"]
    H["HookRunner fires matching hooks\n(on pattern + when_field_* filters)"]
    I["return — dispatched"]

    A --> B
    B --> C
    C -->|"false"| SKIP["return — no-op"]
    C -->|"true"| D
    D --> E
    E --> F
    F -->|"0 rows (already claimed)"| G
    F -->|"1 row"| H
    H --> I
```

### HookRunner::fire_with_dedup — per-hook thread spawn

```mermaid
flowchart TD
    I["HookRunner::fire_with_dedup(event, entity_id, event_type)"]
    J["for hook in configured [[notify.hooks]]"]
    K["on_pattern_match(hook.on, event.kind)"]
    L{"OnMatch result"}
    M["skip this hook"]
    N["when_field_* predicate evaluation\n(inline field predicates on the hook)"]
    O{"all predicates pass?"}
    P["skip this hook"]
    Q["std::thread::spawn — fire-and-forget OS thread"]
    R{"hook.run.is_some()?"}
    S["run_shell_hook(hook, event)\nsh -c <cmd> with RUNKON_NOTIFY_* env vars\npoll every 50ms; kill on timeout_ms (default 10 000)"]
    T{"hook.url.is_some()?"}
    U["run_http_hook(hook, event)\nureq POST <url> with JSON body\n$VAR headers resolved from env\ntimeout_ms (default 10 000)"]

    I --> J
    J --> K
    K --> L
    L -->|"None"| M
    L -->|"Any or RootOnly"| N
    N --> O
    O -->|"false"| P
    O -->|"true"| Q
    Q --> R
    R -->|"yes"| S
    S --> T
    R -->|"no"| T
    T -->|"yes"| U
```

All failures in `run_shell_hook` and `run_http_hook` are logged as `tracing::warn!` and never propagated — hooks are best-effort.

`HookRunner` is provided by `runkon-notify`; it is re-exported from `conductor-core::notify::HookRunner` for use by binaries.

---

## Diagram 4 — Hook filter resolution

Conductor's `HookConfig` (TOML config struct) is translated to `runkon_notify::HookConfig` at dispatch time via `HookConfig::to_runkon_hook_config()`. Filters are encoded as `when_field_*` predicates on the `runkon_notify::HookConfig`; the upstream library evaluates them per event.

```mermaid
flowchart TD
    A["to_runkon_hook_config() — translate conductor HookConfig\nto runkon_notify::HookConfig with when_field_* predicates"]

    B{"root_workflows_only = true?"}
    C["Append :root suffix to each on arm\ne.g. workflow_run.* → workflow_run.*:root"]

    D{"workflow filter set?"}
    E["when_field_eq = (workflow_name, value)"]

    F{"repo filter set?"}
    G["when_field_in = (repo_slug, [value])"]

    H{"step filter set?"}
    I["when_field_in = (step_name, [value])"]

    J{"branch filter set?"}
    K["when_field_glob = (branch, pattern)"]

    L{"threshold_multiple set?"}
    M["when_field_gte = (multiple, value)"]

    N{"gate_pending_ms set?"}
    O["when_field_gte = (pending_ms, value)"]

    P["runkon_notify::HookConfig ready for dispatch"]

    A --> B
    B -->|"yes"| C
    B -->|"no"| D
    C --> D
    D -->|"yes"| E
    D -->|"no"| F
    E --> F
    F -->|"yes"| G
    F -->|"no"| H
    G --> H
    H -->|"yes"| I
    H -->|"no"| J
    I --> J
    J -->|"yes"| K
    J -->|"no"| L
    K --> L
    L -->|"yes"| M
    L -->|"no"| N
    M --> N
    N -->|"yes"| O
    N -->|"no"| P
    O --> P
```

### `on` pattern matching

The `on` field accepts a comma-separated list of patterns. Each sub-pattern may carry a `:root` suffix (injected automatically when `root_workflows_only = true`):

| Pattern | Matches |
|---|---|
| `*` | All events, except `pool.*` and `run.*`, which a hook must name |
| `workflow_run.*` | Any `workflow_run.` event |
| `agent_run.*` | Any `agent_run.` event |
| `gate.*` | Any `gate.` event |
| `gate.waiting` | Exact event name |
| `session.*` | Any `session.` event (`session.idle`) |
| `workflow_run.completed:root` | Only root workflow completions (no parent) |
| `workflow_run.*:root` | All workflow events, root runs only |
| `feature/*` | Branch glob (used in `branch` filter, not `on`) |

An `on` arm that matches no event never fires. Loading the config logs a warning for each one, naming the valid events.

The `:root` suffix causes `runkon-notify` to check that `event.fields["is_root"] == "true"`. Producers set this field when `parent_workflow_run_id.is_none()`. The `root_workflows_only` conductor config field is translated to `:root`-suffixed `on` arms at dispatch time; it is not a separate runtime check.

---

## Diagram 5 — DB table write paths

```mermaid
erDiagram
    notification_log {
        TEXT entity_id PK "run_id or dedup key"
        TEXT event_type PK "e.g. workflow_run.completed"
        TEXT fired_at "ISO 8601 — when claim was won"
    }
```

**Write sequence:**

1. `notification_log` — written via `INSERT OR IGNORE` inside `SqliteDedupStore::try_claim`. Composite PK `(entity_id, event_type)` is the cross-process lock. If a row already exists for `(run_id, "workflow_run.completed")`, the second caller's insert returns 0 rows and `fire_with_dedup` skips hook execution entirely.
2. `gate.waiting` claims `(step_id, "gate_waiting")` for every gate, whether it is announced alone or in a group. A poller claims all the new gates of a run in one transaction, commits, then fires one alert for the gates it won: the single form for one, the grouped form for more. A gate already announced is left out of a later group, so two servers on one conductor home can see a run's gates at different moments without announcing one twice. `feedback.requested` claims `(request_id, "feedback_requested")`. If a claim fails, nothing fires for that item and the next poll retries it.
3. The server's live events (SSE) claim their own `web_event.*` event types, so hooks and live events never suppress each other.

**Indexes** (migration `046_notifications.sql`):
- `idx_notification_log` on `notification_log(entity_id, event_type)` — dedup lookup

`SqliteDedupStore` opens a fresh `rusqlite::Connection` per `try_claim` call (no shared mutex needed; SQLite WAL mode handles concurrent writers).

---

## Shell hook environment variables

All variables are injected into shell hook commands by `runkon-notify` when a hook fires.

> **Renamed from `CONDUCTOR_*`:** Prior to the `runkon-notify` adoption, shell hooks received `CONDUCTOR_EVENT`, `CONDUCTOR_RUN_ID`, etc. These have been replaced by the `RUNKON_NOTIFY_*` prefix. Update any existing hook scripts that reference the old variable names.

### Envelope fields (all events)

| Variable | Value | Notes |
|---|---|---|
| `RUNKON_NOTIFY_KIND` | `workflow_run.completed` etc. | Dotted event kind |
| `RUNKON_NOTIFY_TITLE` | `"Conductor — Workflow Completed"` | Human-readable title |
| `RUNKON_NOTIFY_BODY` | `"my-wf on repo/branch"` | Human-readable body |
| `RUNKON_NOTIFY_SEVERITY` | `info` / `warning` / `error` | Severity level |

### Event fields (via `RUNKON_NOTIFY_FIELD_<UPPER_KEY>`)

All entries in the event `fields` map are injected as `RUNKON_NOTIFY_FIELD_<UPPER_KEY>`. For example, a field `run_id` becomes `RUNKON_NOTIFY_FIELD_RUN_ID`. There are no fields common to every event: each event sets the ones listed under it. Run `conductor notify events` (add `--json` for scripts) to print the same list.

"Always set" is `no` when a variant or condition can leave the field out; the description says which. A field that is always set can still be an empty string.

<!-- BEGIN GENERATED: notify-events -->
#### `workflow_run.completed`

A workflow run finished successfully. (supports `:root`)

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_RUN_ID` | yes | Workflow run ID |
| `RUNKON_NOTIFY_FIELD_WORKFLOW_NAME` | yes | Workflow name |
| `RUNKON_NOTIFY_FIELD_PARENT_WORKFLOW_RUN_ID` | yes | Parent workflow run ID; empty for root runs |
| `RUNKON_NOTIFY_FIELD_REPO_SLUG` | yes | Repository slug |
| `RUNKON_NOTIFY_FIELD_BRANCH` | yes | Branch name |
| `RUNKON_NOTIFY_FIELD_DURATION_MS` | yes | Run duration in ms; empty when unknown |
| `RUNKON_NOTIFY_FIELD_TICKET_URL` | yes | Linked ticket URL; empty when none |
| `RUNKON_NOTIFY_FIELD_URL` | yes | Deep link under `[notifications] web_url`; empty when that is not set |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |
| `RUNKON_NOTIFY_FIELD_IS_ROOT` | yes | `true` when the run has no parent, else `false` |

#### `workflow_run.failed`

A workflow run failed. (supports `:root`)

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_RUN_ID` | yes | Workflow run ID |
| `RUNKON_NOTIFY_FIELD_WORKFLOW_NAME` | yes | Workflow name |
| `RUNKON_NOTIFY_FIELD_PARENT_WORKFLOW_RUN_ID` | yes | Parent workflow run ID; empty for root runs |
| `RUNKON_NOTIFY_FIELD_REPO_SLUG` | yes | Repository slug |
| `RUNKON_NOTIFY_FIELD_BRANCH` | yes | Branch name |
| `RUNKON_NOTIFY_FIELD_DURATION_MS` | yes | Run duration in ms; empty when unknown |
| `RUNKON_NOTIFY_FIELD_TICKET_URL` | yes | Linked ticket URL; empty when none |
| `RUNKON_NOTIFY_FIELD_URL` | yes | Deep link under `[notifications] web_url`; empty when that is not set |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |
| `RUNKON_NOTIFY_FIELD_IS_ROOT` | yes | `true` when the run has no parent, else `false` |
| `RUNKON_NOTIFY_FIELD_CAUSE` | no | Nested failing step, e.g. `workflow:review-pr › submit-review: exited 1`; set only when one was found |
| `RUNKON_NOTIFY_FIELD_ERROR` | no | Error message, ending with ` — cause: <cause>` when a cause was found; set only when there is an error or cause |

#### `workflow_run.stopped`

A workflow run stopped on purpose (a script's FLOW_STOP: refusal, a stop statement, a stopped child or a rejected gate), with its reason. (supports `:root`)

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_RUN_ID` | yes | Workflow run ID |
| `RUNKON_NOTIFY_FIELD_WORKFLOW_NAME` | yes | Workflow name |
| `RUNKON_NOTIFY_FIELD_PARENT_WORKFLOW_RUN_ID` | yes | Parent workflow run ID; empty for root runs |
| `RUNKON_NOTIFY_FIELD_REPO_SLUG` | yes | Repository slug |
| `RUNKON_NOTIFY_FIELD_BRANCH` | yes | Branch name |
| `RUNKON_NOTIFY_FIELD_DURATION_MS` | yes | Run duration in ms; empty when unknown |
| `RUNKON_NOTIFY_FIELD_TICKET_URL` | yes | Linked ticket URL; empty when none |
| `RUNKON_NOTIFY_FIELD_URL` | yes | Deep link under `[notifications] web_url`; empty when that is not set |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |
| `RUNKON_NOTIFY_FIELD_IS_ROOT` | yes | `true` when the run has no parent, else `false` |
| `RUNKON_NOTIFY_FIELD_REASON` | yes | Why the run stopped, e.g. `not merged: required check failing: Test` or `rejected at confirm: <feedback>` |

#### `workflow_run.reaped`

A stuck workflow run was reaped and could not be auto-resumed; not fired since 0.35.0.

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_RUN_ID` | yes | Workflow run ID |
| `RUNKON_NOTIFY_FIELD_WORKFLOW_NAME` | yes | Workflow name |
| `RUNKON_NOTIFY_FIELD_REPO_SLUG` | yes | Repository slug |
| `RUNKON_NOTIFY_FIELD_BRANCH` | yes | Branch name |
| `RUNKON_NOTIFY_FIELD_ERROR` | yes | Why the run could not be resumed |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |

#### `workflow_run.orphan_resumed`

Orphaned or stuck workflow runs were automatically resumed on startup; not fired since 0.35.0.

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_RUN_ID` | yes | First resumed workflow run ID |
| `RUNKON_NOTIFY_FIELD_WORKFLOW_NAME` | yes | Workflow name |
| `RUNKON_NOTIFY_FIELD_REPO_SLUG` | yes | Repository slug |
| `RUNKON_NOTIFY_FIELD_BRANCH` | yes | Branch name |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |

#### `workflow_run.cost_spike`

A completed workflow run cost a multiple of its baseline. (supports `:root`; needs `threshold_multiple` on the hook)

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_RUN_ID` | yes | Workflow run ID |
| `RUNKON_NOTIFY_FIELD_WORKFLOW_NAME` | yes | Workflow name |
| `RUNKON_NOTIFY_FIELD_PARENT_WORKFLOW_RUN_ID` | yes | Parent workflow run ID; empty for root runs |
| `RUNKON_NOTIFY_FIELD_REPO_SLUG` | yes | Repository slug |
| `RUNKON_NOTIFY_FIELD_BRANCH` | yes | Branch name |
| `RUNKON_NOTIFY_FIELD_DURATION_MS` | yes | Run duration in ms; empty when unknown |
| `RUNKON_NOTIFY_FIELD_URL` | yes | Deep link under `[notifications] web_url`; empty when that is not set |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |
| `RUNKON_NOTIFY_FIELD_MULTIPLE` | yes | Multiple over the baseline, e.g. `3.5` |
| `RUNKON_NOTIFY_FIELD_IS_ROOT` | yes | `true` when the run has no parent, else `false` |
| `RUNKON_NOTIFY_FIELD_COST_USD` | yes | Run cost in USD |

#### `workflow_run.duration_spike`

A completed workflow run took a multiple of its baseline duration. (supports `:root`; needs `threshold_multiple` on the hook)

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_RUN_ID` | yes | Workflow run ID |
| `RUNKON_NOTIFY_FIELD_WORKFLOW_NAME` | yes | Workflow name |
| `RUNKON_NOTIFY_FIELD_PARENT_WORKFLOW_RUN_ID` | yes | Parent workflow run ID; empty for root runs |
| `RUNKON_NOTIFY_FIELD_REPO_SLUG` | yes | Repository slug |
| `RUNKON_NOTIFY_FIELD_BRANCH` | yes | Branch name |
| `RUNKON_NOTIFY_FIELD_DURATION_MS` | yes | Run duration in ms; empty when unknown |
| `RUNKON_NOTIFY_FIELD_URL` | yes | Deep link under `[notifications] web_url`; empty when that is not set |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |
| `RUNKON_NOTIFY_FIELD_MULTIPLE` | yes | Multiple over the baseline, e.g. `3.5` |
| `RUNKON_NOTIFY_FIELD_IS_ROOT` | yes | `true` when the run has no parent, else `false` |

#### `agent_run.completed`

A standalone agent run finished successfully (not fired for interactive sessions).

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_RUN_ID` | yes | Agent run ID |
| `RUNKON_NOTIFY_FIELD_REPO_SLUG` | yes | Repository slug |
| `RUNKON_NOTIFY_FIELD_BRANCH` | yes | Branch name |
| `RUNKON_NOTIFY_FIELD_DURATION_MS` | yes | Run duration in ms; empty when unknown |
| `RUNKON_NOTIFY_FIELD_TICKET_URL` | yes | Linked ticket URL; empty when none |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |

#### `agent_run.failed`

A standalone agent run failed.

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_RUN_ID` | yes | Agent run ID |
| `RUNKON_NOTIFY_FIELD_REPO_SLUG` | yes | Repository slug |
| `RUNKON_NOTIFY_FIELD_BRANCH` | yes | Branch name |
| `RUNKON_NOTIFY_FIELD_DURATION_MS` | yes | Run duration in ms; empty when unknown |
| `RUNKON_NOTIFY_FIELD_TICKET_URL` | yes | Linked ticket URL; empty when none |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |
| `RUNKON_NOTIFY_FIELD_ERROR` | no | Error message; set only when the run recorded one |

#### `agent_run.stuck_sign`

An agent step shows a sign of being stuck, such as no change to its worktree in `[agents] stuck_no_change_turns` turns; once per step and sign, and the agent goes on.

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_RUN_ID` | yes | The step's agent run ID; empty when unknown |
| `RUNKON_NOTIFY_FIELD_WORKFLOW_RUN_ID` | yes | The run that has the step (a child run's, maybe) |
| `RUNKON_NOTIFY_FIELD_WORKFLOW_NAME` | yes | Workflow name |
| `RUNKON_NOTIFY_FIELD_STEP_NAME` | yes | The agent step's name |
| `RUNKON_NOTIFY_FIELD_SIGN` | yes | The sign: `no_change` |
| `RUNKON_NOTIFY_FIELD_DETAIL` | yes | What was seen, e.g. `no change to the worktree in 20 turns (turns 1–20)` |
| `RUNKON_NOTIFY_FIELD_TURN` | yes | The agent's turn when it was seen |
| `RUNKON_NOTIFY_FIELD_REPO_SLUG` | yes | Repository slug |
| `RUNKON_NOTIFY_FIELD_BRANCH` | yes | Branch name |
| `RUNKON_NOTIFY_FIELD_URL` | yes | Deep link under `[notifications] web_url`; empty when that is not set |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |

#### `gate.waiting`

A workflow gate waits for a person (a plan, review, merge or release gate); `kind` names which. PR checks and approvals don't send it.

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_RUN_ID` | yes | Workflow step ID for a single gate, workflow run ID for a grouped notification |
| `RUNKON_NOTIFY_FIELD_WORKFLOW_RUN_ID` | yes | The run that owns the gate, to answer it with `step_id` |
| `RUNKON_NOTIFY_FIELD_STEP_ID` | no | The gate's step ID, which an answer has to name; single-gate notifications only |
| `RUNKON_NOTIFY_FIELD_STEP_IDS` | no | The step IDs of the gates, comma-separated; grouped notifications only |
| `RUNKON_NOTIFY_FIELD_STEP_NAME` | yes | Gate step name, or `<n> gates pending` for a grouped notification (`<n>` is `count`) |
| `RUNKON_NOTIFY_FIELD_REPO_SLUG` | no | Repository slug; single-gate notifications only |
| `RUNKON_NOTIFY_FIELD_BRANCH` | no | Branch name; single-gate notifications only |
| `RUNKON_NOTIFY_FIELD_TICKET_URL` | no | Linked ticket URL, empty when none; single-gate notifications only |
| `RUNKON_NOTIFY_FIELD_GATE_PROMPT` | no | The gate's prompt, cut after 8 KiB; single-gate notifications only, and only when the gate has one |
| `RUNKON_NOTIFY_FIELD_COUNT` | no | Number of gates this notification announces; grouped notifications only |
| `RUNKON_NOTIFY_FIELD_KIND` | yes | What the person is asked: `plan_decisions`, `review_stopped`, `review_pushback`, `release`, `merge_sign_off`, `merge_check`, `merge_confirm` or `gate`; for a grouped notification, the oldest gate's |
| `RUNKON_NOTIFY_FIELD_ASKS` | yes | One line saying what the person is asked to do |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |

#### `gate.pending_too_long`

A gate has been waiting longer than `gate_pending_ms` (default 30 minutes). (needs `gate_pending_ms` on the hook)

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_RUN_ID` | yes | Workflow run ID |
| `RUNKON_NOTIFY_FIELD_STEP_ID` | yes | The gate's step ID, which an answer has to name |
| `RUNKON_NOTIFY_FIELD_STEP_NAME` | yes | Gate step name |
| `RUNKON_NOTIFY_FIELD_REPO_SLUG` | yes | Repository slug |
| `RUNKON_NOTIFY_FIELD_BRANCH` | yes | Branch name |
| `RUNKON_NOTIFY_FIELD_DURATION_MS` | yes | Run duration in ms; empty when unknown |
| `RUNKON_NOTIFY_FIELD_URL` | yes | Deep link under `[notifications] web_url`; empty when that is not set |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |
| `RUNKON_NOTIFY_FIELD_PENDING_MS` | yes | How long the gate has been waiting, in ms |

#### `feedback.requested`

A Claude session (RFC 021) waits for a person to allow a tool. Only sessions' permission requests fire it; agents of workflow steps no longer ask (0.56.0, #4829).

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_RUN_ID` | yes | The session's agent run |
| `RUNKON_NOTIFY_FIELD_FEEDBACK_ID` | yes | Feedback request ID |
| `RUNKON_NOTIFY_FIELD_PROMPT_PREVIEW` | yes | First ~100 chars of the prompt |
| `RUNKON_NOTIFY_FIELD_REPO_SLUG` | yes | Repository slug, resolved from the agent run |
| `RUNKON_NOTIFY_FIELD_BRANCH` | yes | Branch name; empty for repo-scoped agents |
| `RUNKON_NOTIFY_FIELD_WORKTREE_SLUG` | yes | Worktree slug; empty for repo-scoped agents |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |

#### `session.idle`

An interactive session finished a turn and has stayed idle for `delay_secs`.

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_RUN_ID` | yes | The agent run |
| `RUNKON_NOTIFY_FIELD_SESSION_ID` | yes | Claude Code session ID; empty when unknown |
| `RUNKON_NOTIFY_FIELD_REPO_SLUG` | yes | Repository slug |
| `RUNKON_NOTIFY_FIELD_BRANCH` | yes | Branch name |
| `RUNKON_NOTIFY_FIELD_WORKTREE_SLUG` | yes | Worktree slug; empty when none |
| `RUNKON_NOTIFY_FIELD_PROMPT_PREVIEW` | yes | First ~100 chars of the turn's prompt |
| `RUNKON_NOTIFY_FIELD_LAST_MESSAGE_PREVIEW` | yes | First ~100 chars of the last assistant message |
| `RUNKON_NOTIFY_FIELD_BACKGROUND_TASKS` | yes | Background tasks still running at `Stop` (`0` when none) |
| `RUNKON_NOTIFY_FIELD_TURN_DURATION_MS` | yes | Prompt to `Stop` in ms; empty when unknown |
| `RUNKON_NOTIFY_FIELD_IDLE_SINCE` | yes | RFC 3339 time of the `Stop` |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |

#### `worktree.created`

A worktree checkout was created (not fired when an existing checkout is adopted).

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_REPO_SLUG` | yes | Repository slug |
| `RUNKON_NOTIFY_FIELD_WORKTREE_SLUG` | yes | Worktree slug |
| `RUNKON_NOTIFY_FIELD_WORKTREE_ID` | yes | Conductor worktree ID |
| `RUNKON_NOTIFY_FIELD_BRANCH` | yes | Branch name |
| `RUNKON_NOTIFY_FIELD_PATH` | yes | Absolute checkout path |
| `RUNKON_NOTIFY_FIELD_BASE_BRANCH` | yes | Base branch; empty when none |
| `RUNKON_NOTIFY_FIELD_PR_NUMBER` | yes | PR number when created with `--from-pr`; empty otherwise |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |

#### `worktree.removed`

A worktree's folder and branch were removed (delete, cleanup, ticket sync or purge); fires once per worktree.

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_REPO_SLUG` | yes | Repository slug |
| `RUNKON_NOTIFY_FIELD_WORKTREE_SLUG` | yes | Worktree slug |
| `RUNKON_NOTIFY_FIELD_WORKTREE_ID` | yes | Conductor worktree ID |
| `RUNKON_NOTIFY_FIELD_BRANCH` | yes | Branch name |
| `RUNKON_NOTIFY_FIELD_PATH` | yes | Absolute checkout path; still set after the folder is gone |
| `RUNKON_NOTIFY_FIELD_BASE_BRANCH` | yes | Base branch; empty when none |
| `RUNKON_NOTIFY_FIELD_PR_NUMBER` | yes | Merged PR number when known (cleanup and ticket sync); empty otherwise |
| `RUNKON_NOTIFY_FIELD_REASON` | yes | `merged`, `abandoned` or `deleted` (record purged without an earlier removal event) |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |

#### `server_key.created`

`conductor server key create` made a `person` key; a `machine` key, and the server's takeover of the old token, send none. It has the key's ID, name and role, never the key.

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_KEY_ID` | yes | The key's ID, as `conductor server key list` shows it |
| `RUNKON_NOTIFY_FIELD_KEY_NAME` | yes | The key's name |
| `RUNKON_NOTIFY_FIELD_KEY_ROLE` | yes | `person`; a machine key sends no event |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the key was made, its `created_at` |

#### `queue.item_parked`

A milestone queue item failed, needs a sign-off or is already fixed: its ticket run failed, `verify-and-merge` refused to merge its PR, its review was a COMMENT, or its run found the ticket already fixed on the base.

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_REPO_SLUG` | yes | Repository slug |
| `RUNKON_NOTIFY_FIELD_TICKET` | yes | The ticket's source ID, e.g. `3496` |
| `RUNKON_NOTIFY_FIELD_TICKET_URL` | yes | Linked ticket URL; empty when none |
| `RUNKON_NOTIFY_FIELD_PR_NUMBER` | yes | The PR's number; empty when not known |
| `RUNKON_NOTIFY_FIELD_PR_URL` | yes | The PR's URL; empty when not known |
| `RUNKON_NOTIFY_FIELD_REASON` | yes | Why the item failed, needs a sign-off or is already fixed, one line |
| `RUNKON_NOTIFY_FIELD_KIND` | yes | What the item asks of a person, from its person request: `failed`, `merge_sign_off` or `already_fixed` |
| `RUNKON_NOTIFY_FIELD_SIGN_OFF_NEEDED` | yes | `true` when `conductor queue approve` resumes it (the review was a COMMENT), else `false`; `kind` is `merge_sign_off` |
| `RUNKON_NOTIFY_FIELD_ALREADY_FIXED` | yes | `true` when the run found the ticket already fixed on the base and a person confirms it (`conductor queue retry --close-as-fixed`), else `false`; `kind` is `already_fixed` |
| `RUNKON_NOTIFY_FIELD_MERGE_RUN_ID` | yes | The `verify-and-merge` run that refused; empty when none ran |
| `RUNKON_NOTIFY_FIELD_RUN_ID` | yes | The run that failed (the ticket run or `verify-and-merge`); empty when none |
| `RUNKON_NOTIFY_FIELD_FAILED_STEP` | yes | The step the run failed at; empty when not known |
| `RUNKON_NOTIFY_FIELD_DEPENDENTS` | yes | Comma-separated `<repo>#<n>` of the items that now wait on it because they depend on it; empty when none |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |

#### `queue.empty`

The milestone queue has nothing left to run: every item merged, was closed as already fixed, failed, waits for a sign-off, a confirmation or another item, or was cancelled.

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_MERGED` | yes | How many items merged |
| `RUNKON_NOTIFY_FIELD_CLOSED` | yes | How many items were closed as already fixed |
| `RUNKON_NOTIFY_FIELD_PARKED` | yes | How many items failed, need a sign-off, are already fixed (to confirm) or wait on one that does |
| `RUNKON_NOTIFY_FIELD_CANCELLED` | yes | How many items were cancelled |
| `RUNKON_NOTIFY_FIELD_PARKED_TICKETS` | yes | Comma-separated `<repo>#<n>` of the items `parked` counts; empty when none |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |

#### `queue.items_not_ready`

The milestone queue checked its new tickets, and some aren't ready: each is held with its questions until it changes or a person starts it anyway (`conductor queue approve`); fires once per set of held tickets.

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_COUNT` | yes | How many queued tickets the check held as not ready |
| `RUNKON_NOTIFY_FIELD_TICKETS` | yes | Comma-separated `<repo>#<n>` of the held tickets |
| `RUNKON_NOTIFY_FIELD_TICKET_URLS` | yes | Space-separated URLs of the held tickets, in the order of `tickets` |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |

#### `queue.disk_hold`

The queue runner holds new work: the file system of the worktrees or of the temp folder has less free space than `[queue] min_free_disk_gb`, so no new ticket run and no new `compute` step starts until there is room; runs in flight go on; fires once per hold.

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_PATH` | yes | The folder whose file system is short of space: `[general] workspace_root` or the temp folder |
| `RUNKON_NOTIFY_FIELD_FREE_GB` | yes | The free space on it, in GB, to one decimal |
| `RUNKON_NOTIFY_FIELD_MIN_FREE_GB` | yes | The limit, `[queue] min_free_disk_gb` |
| `RUNKON_NOTIFY_FIELD_SINCE` | yes | RFC 3339 time the hold began |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |

#### `queue.branch_suites_failed`

The device suites that `[queue.branch_suites]` runs on a base branch failed twice on the same commit: the queue starts no more merges into that branch until a person runs them again (`conductor queue branch-suites --run`) or accepts the failure (`--accept`); fires once per hold.

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_REPO_SLUG` | yes | Repository slug |
| `RUNKON_NOTIFY_FIELD_BASE_BRANCH` | yes | The base branch whose merges the queue holds |
| `RUNKON_NOTIFY_FIELD_SHA` | yes | The commit the device suites failed on, twice |
| `RUNKON_NOTIFY_FIELD_FAILING_TESTS` | yes | The failing checks and tests, comma-separated; empty when the run named none |
| `RUNKON_NOTIFY_FIELD_MERGED_PRS` | yes | The PRs the queue merged into the base since the last good commit, comma-separated (`#12,#13`) |
| `RUNKON_NOTIFY_FIELD_RUN_ID` | yes | The run that failed the second time |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |

#### `queue.release_ready`

A release the milestone queue targets is ready to ship: its milestone has no open issue left (for a repo without a milestone, every queue item for its branch merged), even while other items wait in the queue; fires again if an issue is added and closed before it ships.

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_REPO_SLUG` | yes | Repository slug |
| `RUNKON_NOTIFY_FIELD_VERSION` | yes | The release, such as `0.30.0` |
| `RUNKON_NOTIFY_FIELD_MILESTONE_URL` | yes | The GitHub milestone's issues; empty for a repo without a milestone |
| `RUNKON_NOTIFY_FIELD_MERGED` | yes | How many queue items for its branch merged |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |

#### `queue.release_started`

A release shipped with issues of its milestone still open, and the items queued `--after-release` for it start on the next release's branch anyway: a warning that names the open issues.

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_REPO_SLUG` | yes | Repository slug |
| `RUNKON_NOTIFY_FIELD_VERSION` | yes | The release that shipped |
| `RUNKON_NOTIFY_FIELD_BRANCH` | yes | The next release's branch, which its items now start from |
| `RUNKON_NOTIFY_FIELD_OPEN_ISSUES` | yes | The shipped milestone's issues that were still open, `#n title`, separated by `; ` |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |

#### `queue.needs_conductor`

Queued items wait because their pipeline base needs a newer conductor than the queue runner: install it, then `conductor queue run`; fires once per version needed and runner build.

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_REPO_SLUG` | yes | Repository slug |
| `RUNKON_NOTIFY_FIELD_BASE_BRANCH` | yes | The branch whose items wait |
| `RUNKON_NOTIFY_FIELD_BASE_VERSION` | yes | The pipeline base that branch pins |
| `RUNKON_NOTIFY_FIELD_MIN_CONDUCTOR` | yes | The conductor that base needs: install it |
| `RUNKON_NOTIFY_FIELD_BUILD` | yes | The conductor the queue runner is |
| `RUNKON_NOTIFY_FIELD_ITEMS` | yes | Comma-separated `<repo>#<n>` of the items that wait |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |

#### `pool.granted`

A queue item or a waiting run got its place in a pool. (not sent to a hook with `on = "*"`)

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_REPO_SLUG` | yes | Repository slug of the queue item; empty when the run isn't one's |
| `RUNKON_NOTIFY_FIELD_TICKET` | yes | The queue item's ticket number; empty when the run isn't one's |
| `RUNKON_NOTIFY_FIELD_POOL` | yes | The pool, such as `agent` or `merge:<repo>/<base>` |
| `RUNKON_NOTIFY_FIELD_RUN_ID` | yes | The run that takes the place; empty for a queue item that starts a phase |
| `RUNKON_NOTIFY_FIELD_STEP` | yes | The run's step that needs the place; empty with `run_id` |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |

#### `pool.waiting`

A queue item or a run joined the line for a full pool. (not sent to a hook with `on = "*"`)

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_REPO_SLUG` | yes | Repository slug of the queue item; empty when the run isn't one's |
| `RUNKON_NOTIFY_FIELD_TICKET` | yes | The queue item's ticket number; empty when the run isn't one's |
| `RUNKON_NOTIFY_FIELD_POOL` | yes | The pool, such as `agent` or `merge:<repo>/<base>` |
| `RUNKON_NOTIFY_FIELD_RUN_ID` | yes | The run that takes the place; empty for a queue item that starts a phase |
| `RUNKON_NOTIFY_FIELD_STEP` | yes | The run's step that needs the place; empty with `run_id` |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |

#### `run.suspended`

A run stopped its engine to wait for a place in a pool. (not sent to a hook with `on = "*"`)

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_REPO_SLUG` | yes | Repository slug of the queue item; empty when the run isn't one's |
| `RUNKON_NOTIFY_FIELD_TICKET` | yes | The queue item's ticket number; empty when the run isn't one's |
| `RUNKON_NOTIFY_FIELD_POOL` | yes | The pool the run waits for a place in |
| `RUNKON_NOTIFY_FIELD_RUN_ID` | yes | Workflow run ID |
| `RUNKON_NOTIFY_FIELD_STEP` | yes | The step that needs the place |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |

#### `run.resumed`

The queue resumed a run. (not sent to a hook with `on = "*"`)

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_REPO_SLUG` | yes | Repository slug of the queue item; empty when the run isn't one's |
| `RUNKON_NOTIFY_FIELD_TICKET` | yes | The queue item's ticket number; empty when the run isn't one's |
| `RUNKON_NOTIFY_FIELD_POOL` | yes | The pool that gave the run a place; empty for another reason |
| `RUNKON_NOTIFY_FIELD_RUN_ID` | yes | Workflow run ID |
| `RUNKON_NOTIFY_FIELD_STEP` | yes | The step a retry resumes it from; empty when none was named |
| `RUNKON_NOTIFY_FIELD_REASON` | yes | `granted` (it got its place), `died` (its engine had died) or `retried` (a person retried it) |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |

#### `conductor.idle`

Nothing has run for `[notifications] idle_after_secs` (default 3 minutes): no workflow run does work and no queue item starts one; `reason` says why, the first of something waits on a person, the queue finished, a usage limit, the queue's runner stopped, or nothing to do; fires once per idle spell, and not again when only the reason changes.

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_REASON` | yes | Why conductor is idle: `needs_you`, `queue_done`, `usage_limit`, `runner_stopped` or `nothing_to_do` |
| `RUNKON_NOTIFY_FIELD_TITLE` | yes | The notification's title, e.g. `Idle · needs you` |
| `RUNKON_NOTIFY_FIELD_BODY` | yes | The notification's text: what waits, in one line |
| `RUNKON_NOTIFY_FIELD_URL` | yes | The request's ticket for `needs_you`, else `[notifications] web_url`; empty when neither |
| `RUNKON_NOTIFY_FIELD_SINCE` | yes | RFC 3339 time the idle spell began, the same for the whole spell |
| `RUNKON_NOTIFY_FIELD_REQUEST_KIND` | no | `needs_you`: the request's kind, as `GET /api/needs-you` gives it, e.g. `failed` |
| `RUNKON_NOTIFY_FIELD_SUBJECT` | no | `needs_you`: what the request is about, `<repo>#<n>` or a run ID |
| `RUNKON_NOTIFY_FIELD_TICKET_URL` | no | `needs_you`: the request's ticket URL; empty when none |
| `RUNKON_NOTIFY_FIELD_ASKS` | no | `needs_you`: what the person is asked to do, one line |
| `RUNKON_NOTIFY_FIELD_WAITING` | no | `needs_you`: how many other queue items wait on the request's item |
| `RUNKON_NOTIFY_FIELD_RUN_ID` | no | `needs_you`: the run that asks; empty when none |
| `RUNKON_NOTIFY_FIELD_REQUEST` | no | `needs_you`: the request's key, the `key` of its `needs_you.waiting` |
| `RUNKON_NOTIFY_FIELD_MILESTONE` | no | `queue_done`: the release the items were for, e.g. `1.4.0`; not set when they had none or several |
| `RUNKON_NOTIFY_FIELD_MERGED` | no | `queue_done`: how many items merged or were closed as already fixed |
| `RUNKON_NOTIFY_FIELD_FAILED` | no | `queue_done`: how many items failed, are parked or were cancelled |
| `RUNKON_NOTIFY_FIELD_RESETS_AT` | no | `usage_limit`: RFC 3339 time the usage window resets and work resumes |
| `RUNKON_NOTIFY_FIELD_STOP_REASON` | no | `runner_stopped`: why no runner serves the queue: the runner's last error, or that the queue was stopped or paused |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |

#### `conductor.busy`

Work started again after a `conductor.idle`: the idle spell ended; fires once per spell.

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_SINCE` | yes | RFC 3339 time the idle spell that ended began |
| `RUNKON_NOTIFY_FIELD_DURATION_MS` | yes | How long the idle spell lasted, in ms |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |

#### `needs_you.waiting`

A request is the person's to handle and the watch mode's `notify` lets it through (#4473): it isn't in an agent's hands, or `notify` is `all`; fires once per request, also with several conductor processes and after a restart. At the end of a mode with `notify = none`, one fires with `kind` `summary` and the `count` of requests that wait, and none when nothing waits.

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_KIND` | yes | The request's kind, as `GET /api/needs-you` gives it, e.g. `failed` or `plan_decisions`; `summary` for the notice at the end of a mode with `notify = none` |
| `RUNKON_NOTIFY_FIELD_LABEL` | yes | What the request is about: `<repo>#<n>`, else the run that asks, else its subject's ID; for `summary`, how many requests |
| `RUNKON_NOTIFY_FIELD_REPO` | no | The repo's slug, when the request has one |
| `RUNKON_NOTIFY_FIELD_REPO_SLUG` | no | The same as `repo`; a repo's trusted hooks match on it |
| `RUNKON_NOTIFY_FIELD_TICKET` | no | The ticket's number or key, when the request has one |
| `RUNKON_NOTIFY_FIELD_RUN_ID` | no | The run that asks, when there is one |
| `RUNKON_NOTIFY_FIELD_GATE_STEP_ID` | no | The gate's step, when a gate asks |
| `RUNKON_NOTIFY_FIELD_TITLE` | yes | The notification's title, e.g. `Needs you · Failed: alpha#12` |
| `RUNKON_NOTIFY_FIELD_BODY` | yes | The notification's text: what the person is asked to do |
| `RUNKON_NOTIFY_FIELD_URL` | yes | The request's ticket, else `[notifications] web_url`; empty when neither |
| `RUNKON_NOTIFY_FIELD_LEFT_BY_AGENT` | yes | `true` when an agent watched the request and gave it back (`queue wait --ignore`) or ran out of `[queue] agent_minutes`, else `false` |
| `RUNKON_NOTIFY_FIELD_KEY` | yes | The request's key, the same in both events: made of its gate's step, else the agent run that asks, else its subject and kind |
| `RUNKON_NOTIFY_FIELD_COUNT` | no | `summary`: how many requests wait |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |

#### `needs_you.done`

A request told of with `needs_you.waiting` was answered or is gone, wherever that happened; fires once, and only after a `needs_you.waiting`, so a client can remove its notification.

| Variable | Always set | Description |
|---|---|---|
| `RUNKON_NOTIFY_FIELD_KIND` | yes | The request's kind, as `GET /api/needs-you` gives it, e.g. `failed` or `plan_decisions`; `summary` for the notice at the end of a mode with `notify = none` |
| `RUNKON_NOTIFY_FIELD_LABEL` | yes | What the request is about: `<repo>#<n>`, else the run that asks, else its subject's ID; for `summary`, how many requests |
| `RUNKON_NOTIFY_FIELD_REPO` | no | The repo's slug, when the request has one |
| `RUNKON_NOTIFY_FIELD_REPO_SLUG` | no | The same as `repo`; a repo's trusted hooks match on it |
| `RUNKON_NOTIFY_FIELD_TICKET` | no | The ticket's number or key, when the request has one |
| `RUNKON_NOTIFY_FIELD_RUN_ID` | no | The run that asks, when there is one |
| `RUNKON_NOTIFY_FIELD_GATE_STEP_ID` | no | The gate's step, when a gate asks |
| `RUNKON_NOTIFY_FIELD_TITLE` | yes | The notification's title, e.g. `Needs you · Failed: alpha#12` |
| `RUNKON_NOTIFY_FIELD_BODY` | yes | The notification's text: what the person is asked to do |
| `RUNKON_NOTIFY_FIELD_URL` | yes | The request's ticket, else `[notifications] web_url`; empty when neither |
| `RUNKON_NOTIFY_FIELD_LEFT_BY_AGENT` | yes | `true` when an agent watched the request and gave it back (`queue wait --ignore`) or ran out of `[queue] agent_minutes`, else `false` |
| `RUNKON_NOTIFY_FIELD_KEY` | yes | The request's key, the same in both events: made of its gate's step, else the agent run that asks, else its subject and kind |
| `RUNKON_NOTIFY_FIELD_WAITING_AT` | yes | RFC 3339 time the request was told of |
| `RUNKON_NOTIFY_FIELD_TIMESTAMP` | yes | RFC 3339 time the event was built |

<!-- END GENERATED: notify-events -->

### `agent_run.stuck_sign`

Sent while an agent step runs, when it shows a sign of being stuck (#4090). The one sign so far is `no_change`: a step whose agent has `can_commit: true` took `[agents] stuck_no_change_turns` turns (default 20, `0` turns it off) and its worktree stayed the same. The engine sends it from the agent's event drain, the first time the sign is seen on a step occurrence (run, step and iteration); an attempt that goes on after a stop at the turn limit doesn't send it again. It never stops the agent. `queue wait` returns the sign once as `stuck`, and the run's API, `queue status` and the run view show it. Why only this sign, and its threshold: [the report](perf/stuck-signs-report.md).

### Queue events

`queue.item_parked` fires from the queue runner (`conductor queue run`) when an item fails or needs a sign-off: the ticket run failed, was cancelled or ended without an approved review (`failed_step` and `run_id` name where, `reason` carries the error), it couldn't start (`run_id` and `failed_step` are empty, `reason` carries the error), or its engine died more often than the runner resumes it (`reason` is `interrupted: run <id> died after <n> resumes`); the PR's review was posted as a COMMENT (`sign_off_needed` is `true`; `conductor queue approve <ticket>` resumes it); or `verify-and-merge` refused (`reason` carries its one-line refusal). A run that found the ticket already fixed on the base (#3891) fires it with `already_fixed` `true`, the title "Already fixed, confirm" and the reason `already fixed on <base> by <commit>: confirm and close the issue (evidence: <comment url>)`; nothing failed, and `conductor queue retry <ticket> --close-as-fixed` closes the issue. The items that wait on it because they depend on it are listed in `dependents` and get no event of their own. The body and `pr_number` name the PR when there is one. It is deduped on the item, the run and the time it stopped, so a restarted runner doesn't announce it twice. The title and body say "failed" (or "already fixed, confirm"); the event keeps its name, because hooks filter on it. It also fires again for an item that needs a person again without a new failure (#3877): one retried with `conductor queue retry --after <other>` whose `<other>` failed, needs a sign-off, was found already fixed or left the queue (the reason names it, such as `<repo>#<n>, which it waited on, failed: <its reason>`), and one marked as being fixed (`conductor queue fixing`) whose mark ran out, with the reason `marked as being fixed ("<note>") <N>h ago, and the mark ran out: <the failure>`. Clearing a mark with `--clear` fires nothing. The title and `kind` come from the parked item's person request, the same one `conductor needs-you` and `GET /api/needs-you` show (#3928): `failed` ("Queue ticket failed"), `merge_sign_off` ("PR needs sign-off") or `already_fixed` ("Already fixed, confirm"); `sign_off_needed` and `already_fixed` follow from it.

`queue.empty` fires once from the queue runner when the queue goes from something to run to nothing (every item merged, closed as already fixed, failed, waiting or cancelled). The body counts the failed items, the sign-offs, the already-fixed items to confirm and the items waiting on another apart; `parked` and `parked_tickets` hold them together, and `closed` counts the items closed as already fixed. A runner started on an idle queue says nothing. An item marked as being fixed counts as left to run, so the event waits until its mark ends. Each parked item is sorted by its person request: a failure, a sign-off or an already-fixed item; a failure being fixed or a dependency park waits; a ticket held as not ready is in none of the lists. See [queue.md](queue.md).

`queue.items_not_ready` fires from the queue runner once it has checked every new ticket and some are held as not ready (#3872). One event lists all the held tickets: the body gives each one's first question, `tickets` and `ticket_urls` list them. Held tickets get no `queue.item_parked` of their own. It is deduped on the held items and the version of each ticket that was checked, so a restart says nothing new, and a ticket that changed and is held again is announced again. See [Checking tickets before they start](queue.md#checking-tickets-before-they-start).

`queue.disk_hold` fires from the queue runner when free space on the file system of `[general] workspace_root`, or of the runner's temp folder, falls below `[queue] min_free_disk_gb` (#4449). `path` names the folder that is short, `free_gb` how much it has left. Until there is room again the runner starts no new ticket run and no new `compute` step; runs in flight go on. It fires once per hold: deduped on the time the hold began, which a restarted runner carries over, so neither a poll nor a restart announces it again. Once the hold ends by itself, the next one is announced again. See [Disk space holds](queue.md#disk-space-holds).

`queue.release_ready`, `queue.release_started` and `queue.needs_conductor` fire from the queue runner about releases (#3819; [Waiting for a release to ship](queue.md#waiting-for-a-release-to-ship)). `queue.release_ready` says a release is ready to ship: its milestone's last open issue closed (without a milestone, all its items merged or were closed), even with other items waiting in the queue. It is deduped on the release and its milestone's issues, so an issue added later and closed announces it again. `queue.release_started` warns that a release shipped with open issues, which `open_issues` names, and that the items queued after it start anyway; it is deduped on the release and the new branch. `queue.needs_conductor` says the pipeline base of a branch with queued items needs a newer conductor than the runner: `min_conductor` is the one to install, then `conductor queue run`. It is deduped on that version and the runner's.

`pool.granted`, `pool.waiting`, `run.suspended` and `run.resumed` are the queue runner's events about places in the queue's pools and resumed runs (#4020, #4021; [Gates and slots](queue.md#gates-and-slots)). They are frequent and need no action, so only a hook that names one, or its prefix (`pool.*`, `run.*`), gets them; `on = "*"` doesn't. They aren't deduped. `run.resumed` with the reason `died` also fires for a run outside the queue, and takes the place of `workflow_run.orphan_resumed` and `workflow_run.reaped`: only the queue runner resumes a dead run now ([After a restart](queue.md#after-a-restart)).

### `conductor.idle` and `conductor.busy`

`conductor.idle` says that no work is being done anywhere, and why (#4044): one event for a quiet stretch, in place of one per gate, failure or merge, for a hook that tells a phone. Conductor is busy while a workflow run does work, root or child, from the queue or started by hand, and while a queue item starts a run. A run that waits at a gate or for a usage reset does no work, nor does a parent whose child waits. Idle has to last `[notifications] idle_after_secs` (default 180) before it counts, so the gap between one item ending and the next starting never fires it; a busy moment inside that time starts it over.

`reason` is the first that applies, with the title and body the event gives:

| `reason` | Title | Body |
|---|---|---|
| `needs_you` | `Idle · needs you` | The request that blocks the most queue items (else the oldest): `<repo>#<n> failed: <its reason>. 3 more tickets wait on it.` For a failed run outside the queue, `<run ID> failed: <its error>.` A request other than a failure says what it asks. |
| `queue_done` | `Idle · queue done` | The items that finished since the last busy stretch: `1.4.0: 6 merged.`, with `, 1 failed` when any failed, were parked or cancelled. The milestone is there when every item was for one `release/<version>`. |
| `usage_limit` | `Idle · usage limit` | `Resumes at 7:20 PM.`, in local time; `resets_at` gives the time. |
| `runner_stopped` | `Idle · queue stopped` | `The runner exited: <reason>.`, or `The queue is paused: <note>.` |
| `nothing_to_do` | `Idle · nothing to do` | `The queue is empty and nothing is running.`, or `Nothing is running; <n> queued items wait.` when the items left wait for something else (a release, a disk hold). |

One idle spell fires `conductor.idle` once: a change of reason inside the spell fires nothing. `conductor.busy` fires once when work starts again, with how long the spell lasted. The API server fires them from its poll loop, so a machine without a running server gets none; the spell is kept in the database (`_conductor_meta`, key `conductor_idle_spell`), so after a restart each spell is announced once. Both are deduped in `notification_log` on the time the spell began. Like `queue.empty`, they need a sink: `[notifications] enabled = true` or a `[[notify.hooks]]` entry. `GET /api/idle` and `idle_changed` on `/api/events` give the same spell to a client ([the web guide](user-guides/getting-started-web.md#idle)), and `conductor statusline` shows its reason.

```toml
[notifications]
idle_after_secs = 180   # default; 0 counts the first idle poll

[[notify.hooks]]
on = "conductor.idle"
run = 'notify-send "$RUNKON_NOTIFY_FIELD_TITLE" "$RUNKON_NOTIFY_FIELD_BODY"'
```

### `needs_you.waiting` and `needs_you.done`

`needs_you.waiting` tells a person of a request that is theirs to handle, and only of that (#4473): a gate, a Claude session's permission request, an item that failed, is held or needs a sign-off, as `needs-you` lists them. A failed run outside the queue is listed too, but fires neither `needs_you.waiting` nor `needs_you.done`: `workflow_run.failed` (or `workflow_run.stopped`) tells of it, once. A request **in an agent's hands** isn't told of: the watch mode and the repo's `[queue.agent]` let an agent act on it, an agent's `queue wait` covers it (running, or returned less than `[queue] agent_minutes` ago), that wait didn't name it in `--ignore`, and it has waited less than `agent_minutes` (default 15) or has a `queue fixing` mark that lasts. When one of these stops holding it fires then, with `left_by_agent = true` when an agent gave it back with `--ignore` or ran out of time. A wait given `--since` doesn't give back what its cursor reported: only `--ignore` does. A request outside the queue is always the person's. The rule, and how waits are recorded, are in [What a person is told of](queue.md#what-a-person-is-told-of).

The mode's `notify` decides what goes through: `unhandled` (the default) what isn't in an agent's hands, `all` every request at once, `none` nothing. When a mode with `none` ends, one `needs_you.waiting` with `kind = "summary"` and a `count` says how many requests wait; nothing fires when none waits, and the requests it counted aren't told of again one by one.

Each request fires `needs_you.waiting` once, also with several conductor processes running and after a restart: the API server fires it from its poll loop, and the request's row in `needs_you_notices` is claimed by one process only. `needs_you.done` fires once when a request that was told of is answered or gone, wherever that happened, so a client can remove its notification; a request never told of fires no `needs_you.done`. `key` is the same in both. Both are deduped in `notification_log` as well, and need a sink like `conductor.idle`, or `[notifications.apns]`: Apple push to the iPhone app follows the same notices, so it can replace a hook such as ntfy ([Apple push](user-guides/getting-started-web.md#apple-push)).

#### Moving a hook to `needs_you.waiting`

The existing events stay as they are: `gate.waiting`, `feedback.requested`, `queue.item_parked`, `workflow_run.failed` and the others fire as before, whether or not an agent handles what they announce. A hook moves over by changing its `on`. A hook that tells a phone of every gate, question and parked item:

```toml
[[notify.hooks]]
on = "gate.waiting, feedback.requested, queue.item_parked"
run = 'notify-send "$RUNKON_NOTIFY_TITLE" "$RUNKON_NOTIFY_BODY"'
```

becomes one that is told only of what no agent is handling, and can clear the notification when it is done:

```toml
[[notify.hooks]]
on = "needs_you.waiting"
run = 'notify-send "$RUNKON_NOTIFY_FIELD_TITLE" "$RUNKON_NOTIFY_FIELD_BODY"'

[[notify.hooks]]
on = "needs_you.done"
run = 'my-phone-notify --remove "$RUNKON_NOTIFY_FIELD_KEY"'
```

`needs_you.waiting` has the request's `kind` and `label`, its `repo`, `ticket`, `run_id` and `gate_step_id` when it has them, `title`, `body`, `url` and `left_by_agent`. Keep a hook on `workflow_run.failed` for the runs outside the queue, and for a failed run you want to hear of even while an agent retries it.

A script step that says it waits for a person (`event wait person <message>`, [script events](workflow/language.md#script), #4616) is a request of the kind `script_wait`, labelled "Script waits for you", whose body is the script's message, such as `Allow access in the dialog on this Mac`. It is always the person's, also in a watch mode that lets agents answer gates, so `needs_you.waiting` fires for it at once. It fires once for a wait: the script sending the same wait again doesn't fire it again, and a new message does, as a new request. `needs_you.done` fires when the script clears the wait or the step ends. `run_id` is the run of the script's step, and the iPhone app opens that run. Nothing in conductor answers it: the script goes on once the person has done it.

An interactive Claude Code session that waits for a permission to use a tool (its `PermissionRequest` hook, RFC 021) is a request of the kind `permission`, labelled "Permission", whose body is `This is a Claude session's permission request: answer it where the session runs.` (#4802). It is always the person's, so `needs_you.waiting` fires for it at once, once for each request. `needs_you.done` fires when the session's hook closes it (the tool ran, the person wrote the next prompt, the session stopped or ended). Its `key` is `question|<agent run id>`, the key agents' questions had before 0.56.0, so a request told of before isn't told of again, and the iPhone app opens that agent run. Nothing in conductor answers it. The `feedback_requested` live event on `/api/events` has the `kind` `permission`. Agents of workflow steps no longer ask (#4829): a pending request an agent left before the upgrade isn't listed, and fires nothing.

### Worktree events

`worktree.created` and `worktree.removed` fire from `conductor-core`'s worktree code, so the CLI, MCP, the API server, ticket sync, the background merged-PR cleanup and the queue runner's cleanup after a merge all fire them. The fields are listed under each event above.

- `worktree.created` fires after the checkout, dependency install and database row exist. `worktree adopt` does not fire it.
- `worktree.removed` fires after the folder and branch are gone: from `worktree delete`, `worktree cleanup` (merged PRs), the queue runner after an item's merge, closed-ticket sync, stale-worktree reaping and `worktree purge`. `path` stays set so a hook can match caches keyed by the checkout path.
- A `worktree delete` that is refused fires nothing (#4827): one in use, one merged or abandoned already, and one with uncommitted files or commits on no remote that wasn't confirmed or given `--discard-work` (`discard_work` over the API and MCP). Nothing was removed.
- `reason` is `merged` (the worktree ended merged), `abandoned` (deleted while unmerged) or `deleted` (`purge` removed a completed record whose removal was never announced, such as one completed before these events existed, so a hook can clean up after worktrees that are already gone). The first `purge` after an upgrade can therefore fire many events in a row.
- Bulk removals (`cleanup`, reaping, `purge`, ticket sync) wait for each worktree's hooks before moving to the next, so N removals can take up to N times the hooks' timeouts. Hooks of different worktrees never overlap, so cleanup scripts can share caches or simulators safely.
- `worktree.removed` fires once per worktree ID, deduped in `notification_log`, even when several processes clean up at once. With no hooks configured nothing is recorded, so a hook added later still hears about old records when they are purged.
- These hooks run synchronously: the command that triggered the event waits for them, up to the longest hook `timeout_ms` (default 10 s) plus a short grace period, so a short-lived CLI command doesn't exit before the hook runs.
- A failing or timed-out hook is logged and never stops the create or removal.
- Unlike other events, a hook with both `run` and `url` runs only its `run` command for worktree events.

Example: remove per-worktree build caches when a worktree goes away.

```toml
[[notify.hooks]]
on = "worktree.removed"
run = 'rm -rf "$HOME/.cache/my-builds/$RUNKON_NOTIFY_FIELD_WORKTREE_SLUG"'
```

### `server_key.created`

`conductor server key create` sends `server_key.created` once it has stored and printed a new `person` key, so the owner hears of a key they didn't make. Its title is `New person key`, its severity `warning`, and its body names the key and the command that revokes it. `timestamp` is the key's `created_at`, as `server key list` shows it. A `machine` key sends none, and neither does the server's takeover of the old token (`server-token`).

- The event has the key's ID, name and role, never the key or its digest.
- As for the worktree events, the command waits for the hooks, up to the longest `timeout_ms` (default 10 s) plus a short grace period, and a hook with both `run` and `url` runs only its `run` command.
- A failing or timed-out hook is logged and never undoes or fails `create`: the key is stored before the hooks run.
- With `on = "*"` a hook gets it too.

### `session.idle`

Fires when an interactive Claude Code session (RFC 021) finished a turn and has stayed idle for `delay_secs`: the developer's move. It is separate from `feedback.requested` (blocked on a permission prompt), so a hook can route or silence it with its own `on` filter.

The fields are listed under `session.idle` above.

The body is `<worktree slug>: <last message preview>`.

A session started in a registered repo's main checkout also fires `session.idle` and `feedback.requested`. It has no worktree, so the body starts with the repo slug, and `worktree_slug` and `branch` are empty.

Firing rules:

- Only after a `Stop`; never on `SessionStart` (a new or resumed session is idle before any turn), and never for headless runs.
- Only once the session has been idle for `delay_secs`. A prompt within the delay clears the idle period and nothing fires.
- Once per idle period, deduped on `(run_id, idle_since)` in `notification_log`, so two processes that see it notify once. A later turn is a new period.
- Sessions with background tasks still notify; the count is in `background_tasks`.
- Idle periods older than 24h when first observed are not announced.
- Needs a sink: `[notifications] enabled = true` or at least one `[[notify.hooks]]`.

```toml
[notifications.session_idle]
delay_secs = 30     # default; 0 fires immediately
```

`agent_run.completed` no longer fires for interactive sessions (closing one is not news); `agent_run.failed` still does.

---

`feedback.requested` and `gate.waiting` hooks fire from the API server's poll loop, whether or not `[notifications] enabled` is set; a machine without a running server announces none. Each item is announced once. Permission requests older than 24h when first observed are not announced; a gate that is still waiting is announced at any age.

`gate.waiting` covers only the gates that wait for a person: a `human_approval` or `human_review` gate that is waiting, unanswered, in a run that hasn't ended, including the runs of queue items (#3928). The wait model behind `conductor needs-you` uses the same test. A `pr_checks`, `pr_approval` or quality gate waits on a resource and sends no `gate.waiting`, so the legacy `[notifications.workflows]` keys `on_gate_ci` and `on_gate_pr_review` no longer affect it. The title names what the person is asked (`Conductor — Gate Waiting: Plan decisions`), and the `kind` and `asks` fields carry it.

`gate.pending_too_long` still covers every waiting gate, whatever its type. Its `pending_ms` is measured from the gate's `started_at` by one helper, `waits::waited_for`, which reads both stored time formats (RFC 3339 and `YYYY-MM-DD HH:MM:SS`); a gate stored in the second format used to count as waiting 0 ms and never fired.

## HTTP hook payload

HTTP hooks receive a JSON POST body built from the `runkon_notify::Event` fields. Header values starting with `$` are resolved from the process environment (e.g. `Authorization: $SLACK_TOKEN`).

Example for `workflow_run.completed`:

```json
{
  "event": "workflow_run.completed",
  "title": "Conductor — Workflow Completed",
  "body": "ticket-to-pr on conductor-ai/feat-123",
  "severity": "info",
  "fields": {
    "run_id": "01ABCDEF...",
    "timestamp": "2025-04-16T14:00:00Z",
    "url": "https://conductor.example.com/repos/.../runs/...",
    "repo_slug": "conductor-ai",
    "branch": "feat/123",
    "duration_ms": "42000",
    "workflow_name": "ticket-to-pr",
    "ticket_url": "https://github.com/org/repo/issues/123",
    "parent_workflow_run_id": "",
    "is_root": "true"
  }
}
```

See `docs/examples/hooks/` for working shell and HTTP hook examples.

---

## Repo hooks (`.conductor/config.toml`)

A registered repo can ship `[[notify.hooks]]` of its own, so a hook one repo needs (say, pruning DerivedData when its worktrees are removed) doesn't have to be installed by hand on every machine. They are off until you opt in per repo.

```toml
# ~/.conductor/config.toml (yours)
[repos.ios-app]
trust_hooks = true
```

```toml
# <repo>/.conductor/config.toml (committed to the repo's default branch)
[[notify.hooks]]
on = "worktree.removed"
script = ".conductor/hooks/prune-derived-data.sh"   # repo-relative path
timeout_ms = 30000
```

**Rules**

- **Trust.** Without `[repos.<slug>] trust_hooks = true` the repo's hooks never run. `conductor notify hooks` still lists them, marked "declared but not trusted". Hooks aren't pinned: anyone who can merge to the default branch can already run code through `.conductor/scripts/*` and `postinstall`.
- **Committed default branch only.** The table and each script are read with `git show` from the commit the repo's **local** default branch points at (`[defaults] default_branch`, resolved as for the repo itself). Worktrees, other branches, a `--from-pr` checkout and uncommitted edits in the main checkout can't add or change a hook. The local branch moves when you pull, not when you fetch. (The branch name itself comes from the main checkout's working-tree `.conductor/config.toml`, as everywhere else; an uncommitted edit there can pick another local branch, never uncommitted hook content.)
- **Scripts, not shell strings.** A hook names a `script`. Conductor copies that blob to `~/.conductor/cache/repo-hooks/<slug>/<blob-sha>` (mode 0755) and runs the copy from the main checkout, with the same `RUNKON_NOTIFY_*` environment as any shell hook. A script that calls other repo files reads them from the main checkout's working tree. Cached copies are not pruned.
- **Rejected entries.** `run` is rejected, so a command can't reach an uncommitted file through a relative path. `url` (and `headers`) is rejected too: `$VAR` headers could send environment secrets to a URL the repo picks. A missing `script`, an absolute path or one containing `..`, and a script that isn't in the commit are rejected as well. Each rejection is logged and listed by `conductor notify hooks`; the other hooks in the file still load.
- **Own repo only.** Every repo hook gets an automatic `repo = <slug>` filter that the repo can't override. It never sees another repo's events, or events that belong to no repo (so `conductor notify test` doesn't reach it).
- **Same runtime as your hooks.** Same `on`, `timeout_ms` and filter fields, same dedup, same failure handling: a failing or slow hook is logged and never blocks the event or the operation. Repo hooks sit after yours in the same runner. Every firing is logged with `source = "repo:<slug>"`.
- **Caching.** Parsed hooks are cached per repo by the default branch's commit SHA. An event for a trusted repo costs one `git rev-parse`.

**Not the same as `[hooks.<workflow>]`.** The repo's `.conductor/config.toml` also has `[hooks.<workflow>]` (`on_complete` / `on_fail`), which chains one workflow after another (see `conductor-core/src/hooks.rs`). `[[notify.hooks]]` is a separate table that reacts to notification events.

---

## Security model

Shell hooks run user-configured commands via `sh -c <hook.run>`. The command string is read directly from `config.toml` and is **not** validated, sandboxed, or restricted to an allow-list. Event data is passed safely through environment variables, but the hook body itself executes with full shell privileges as the conductor user.

**Threat:** anyone who can write to `~/.conductor/config.toml` — or to a repo-local `.conductor/config.toml` that conductor reads — can achieve arbitrary code execution under the conductor user on the next matching event.

**Implications:**

- Treat conductor config files as trusted input. Do not source them from a shared writable location, and do not check repo-local `.conductor/config.toml` from a branch you would not run code from.
- Untrusted PRs that modify `.conductor/config.toml` should be reviewed for hook additions/changes the same way you would review a `Makefile` change — they are equivalent in privilege.
- HTTP hooks have a smaller blast radius (only the configured URL is reachable; secrets in `$VAR` headers come from the host process environment), but the URL itself is still arbitrary — apply the same trust model to the config file.
- Conductor does not currently provide a hook allow-list, sandbox, or signed-config mechanism. Defense relies on filesystem permissions on the config file.
- **Repo-declared hooks** are the one case where a repo supplies hooks: they run only for repos you opt in with `[repos.<slug>] trust_hooks = true`, only from the default branch's committed tree, and only as committed scripts (no `run`, no `url`). Opting in trusts everyone who can merge to that branch, which is the trust `.conductor/scripts/*` already needs. See [Repo hooks](#repo-hooks-conductorconfigtoml).
