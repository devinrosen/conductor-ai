# TUI Threading Model

This document diagrams the conductor-tui threading architecture: how the main thread,
background threads, and channels interact to keep the UI responsive while all blocking
work happens off-thread.

---

## Diagram 1 — Thread topology

```mermaid
graph LR
    subgraph Main["Main Thread"]
        direction TB
        E1["crossterm input drain\n(high priority)"]
        E2["background action drain\n(low priority)"]
        UP["app.update(action)"]
        RD["ratatui render\n(dirty-flag gated)"]
        E1 --> UP --> RD
        E2 --> UP
    end

    subgraph BS["BackgroundSender (cloneable wrapper)"]
        direction TB
        ATX["mpsc::Sender&lt;Action&gt;\n(action_tx)"]
        WTX["mpsc::Sender&lt;Wake&gt;\n(wake_tx)"]
    end

    subgraph BG["Background Threads"]
        direction TB
        T0["crossterm input reader\nblocks until a terminal event\n→ Wake::Input, or Action::Resize"]
        T1["tick timer\nevery 200ms → Action::Tick"]
        T2["spawn_db_poller\nevery 5s → Action::DataRefreshed"]
        T3["spawn_ticket_sync\nevery sync_interval_minutes, only with no API server; off at 0\n→ TicketSyncComplete/Failed/Done"]
        T4["spawn_workflow_in_background\non-demand, shutdown via Arc&lt;AtomicBool&gt;\n→ WorkflowStarted / WorkflowCompleted / BackgroundError"]
        T5["spawn_pr_fetch_once\none-shot, PrFetchGuard AtomicBool dedup\n→ Action::PrsRefreshed"]
        T6["spawn_main_health_check\none-shot on worktree create\n→ Action::MainHealthCheckComplete"]
        T7["anonymous spawn (handle_delete)\none-shot, has_merged_pr() check\n→ Action::DeleteWorktreeReady"]
    end

    subgraph Shared["Arc-shared mutable state"]
        S1["Arc&lt;Mutex&lt;Option&lt;String&gt;&gt;&gt;\nselected_worktree_id"]
        S2["Arc&lt;Mutex&lt;Option&lt;String&gt;&gt;&gt;\nselected_repo_id"]
    end

    T0 -- "key event → input_rx\n+ Wake::Input → wake_rx" --> Main
    T0 -- "Action::Resize via BackgroundSender" --> BS
    T1 -- "Action::Tick via BackgroundSender" --> BS
    T2 -- "Action::DataRefreshed via BackgroundSender" --> BS
    T3 -- "TicketSync* via BackgroundSender" --> BS
    T4 -- "Workflow* via BackgroundSender" --> BS
    T5 -- "PrsRefreshed via BackgroundSender" --> BS
    T6 -- "MainHealthCheckComplete via BackgroundSender" --> BS
    T7 -- "DeleteWorktreeReady via BackgroundSender" --> BS
    BS -- "action → bg_rx\n+ Wake::Background → wake_rx" --> Main
    Main -- "read" --> Shared
    T2 -- "read" --> Shared
```

**Drain order:** `input_rx` is always drained before `bg_rx`. The main loop blocks on
`wake_rx` (blocking nothing), then processes input first, background second.
Rendering only happens when the `dirty` flag is set by `app.update()`.

**When a tick redraws:** most ticks don't. `Action::Tick` asks for a redraw only when time
changed something on screen:

| On screen | Redraw |
|---|---|
| A running agent's elapsed time (worktree detail) | about once a second |
| Needs you waits (workflow column), the time left until a usage limit resets (run detail) | about every 10 s |
| A status message | once, when it expires after 4 s |

`AppState::clock_redraw_interval()` decides the first two rows. Anything new that renders the
current time, or an animation, must be added there, or it freezes until the next action.
`Modal::Progress` is static text, so it needs no redraw on ticks. A terminal resize sends
`Action::Resize`, which always redraws.

The input reader holds crossterm's reader lock while it blocks, so don't call
`crossterm::cursor::position()` while the TUI runs: it needs the same lock and would time out.

---

## Diagram 2 — DB poll throttle tiers

The `spawn_db_poller` thread wakes every **5 seconds**. Its `DataPoller` keeps one
connection and loads the dashboard data only when something changed: `PRAGMA data_version`
(another connection committed), the connection's own `total_changes()`, or the selected
worktree. It also loads when the last load is `MAX_DATA_STALENESS` (60 s) old, so
clock-dependent fields such as time-left estimates don't freeze. Each workflow's history
for the estimates is cached until `data_version` changes.

```mermaid
graph TD
    A["tick every 5s"] --> S["spool drain"]
    A --> C{"last reap\n≥ 30s ago?"}
    C -- yes --> D["reap_orphaned_runs()\ndismiss_expired_feedback_requests()\nreap_stale_worktrees()\ncleanup_merged_worktrees() (only with no API server)\nrecover_stuck_steps()\nreap_orphaned_workflow_runs()\nreap_finalization_stuck_workflow_runs()"]
    C -- no --> E["skip"]
    A --> V{"data_version, own writes\nor worktree changed,\nor last load ≥ 60s ago?"}
    V -- yes --> B["load → Action::DataRefreshed"]
    V -- no --> N["no queries, nothing sent"]
    A --> T["transcript ingest, session-idle\nand gate/feedback notifiers\n(every tick)"]
```

| Constant | Interval | What runs |
|---|---|---|
| _(outer tick)_ | 5s | Spool drain, transcript ingest, notifiers; a load when something changed |
| `MAX_DATA_STALENESS` | 60s | A load even when nothing changed |
| `REAP_INTERVAL_SECS` | 30s | Orphan reaping, stale worktree cleanup, stuck step recovery, and the cleanup of merged worktrees while no API server runs |
| `TICKET_SYNC_STALE_SECS` | 300s | Ticket sync staleness guard — skip if recently synced |

The API server owns the cleanup of merged worktrees (#4352). The TUI does it only while no server is
registered on this conductor home (`process_registry::running_server()`), and logs which of the two
does it whenever that changes.

The ticket sync timer works the same way: the API server syncs every repo's tickets every
`[general] sync_interval_minutes` (`conductor-server/src/ticket_sync.rs`), and the TUI's
`spawn_ticket_sync` syncs only while no server is registered. `0` turns both off. The manual sync
(`spawn_ticket_sync_once`, the `s` key) and the per-repo sync (`spawn_ticket_sync_for_repo`, with
its staleness guard of `TICKET_SYNC_STALE_SECS`) run either way.

---

## Diagram 3 — Canonical blocking-op handoff

This sequence is the pattern required by the [TUI threading rule](../CLAUDE.md#never-block-the-tui-main-thread) in `CLAUDE.md`.
Every blocking call (git, subprocess, network, large file I/O) follows this flow.

```mermaid
sequenceDiagram
    participant U as User
    participant MT as Main Thread
    participant BS as BackgroundSender
    participant BT as Spawned Thread
    participant DB as SQLite / OS

    U->>MT: key press triggers action
    MT->>MT: clone bg_tx, capture params
    MT->>MT: set Modal::Progress (non-dismissable)
    MT->>BT: std::thread::spawn(move || { ... })
    BT->>DB: open fresh DB connection
    BT->>DB: run blocking op (git / network / file I/O)
    DB-->>BT: result
    BT->>BS: bg_tx.send(Action::*Complete { result })
    BS->>MT: action pushed to bg_rx
    BS->>MT: Wake::Background sent to wake_rx (unblocks wait())
    MT->>MT: drain_background() receives Action::*Complete
    MT->>MT: clear Modal::Progress
    alt success
        MT->>MT: update state / show status_message
    else error
        MT->>MT: set Modal::Error { message }
    end
    MT->>MT: dirty = true → ratatui render
```

In code:

```rust
// 1. Capture data needed by the thread
let tx = self.bg_tx.clone();
let repo_slug = repo_slug.clone();
let wt_slug = wt_slug.clone();

// 2. Show a non-dismissable progress modal
self.state.modal = Modal::Progress { message: "Pushing branch…".into() };

// 3. Do the work off-thread
std::thread::spawn(move || {
    // No unwrap() here: a failure goes back as the action's Err.
    let result = (|| -> anyhow::Result<String> {
        let db = open_database(&db_path())?;
        let config = Config::load()?;
        Ok(WorktreeManager::new(&db, &config).push(&repo_slug, &wt_slug)?)
    })();
    let _ = tx.send(Action::PushComplete { result: result.map_err(|e| e.to_string()) });
});

// 4. Handle the result action back on the main thread
Action::PushComplete { result } => {
    self.state.modal = Modal::None;
    match result {
        Ok(msg) => self.state.status_message = Some(msg),
        Err(e)  => self.state.modal = Modal::Error { message: e },
    }
}
```

What counts as blocking: anything in `conductor-core` that calls `std::process::Command` (all git operations, the `gh` CLI, dependency installs), large file reads (agent logs) and slow DB queries.

---

## Reference implementations

These call sites already follow the canonical pattern above.

| Implementation | File | Blocking op | Action sent |
|---|---|---|---|
| PR merged check | `crud_operations.rs:442` | `has_merged_pr()` — `gh pr list` subprocess | `Action::DeleteWorktreeReady` |
| Main health check | `crud_operations.rs:564` | `check_main_health()` — git fetch/status | `Action::MainHealthCheckComplete` |
| Workflow execution | `workflow_management.rs:1175` | `execute_workflow_standalone()` — conductor subprocess | `WorkflowStarted` / `WorkflowCompleted` |
| Workflow resume | `workflow_management.rs` (`handle_resume_workflow` asks for confirmation), `modal_dialog.rs` (`ConfirmAction::ResumeWorkflow` spawns the thread) | `resume_run()`, which checks the resume and may probe the usage, then `resume_workflow_standalone()` — runs the workflow. A refusal shows after the confirmation | `Action::BackgroundSuccess` |
| PR fetch | `background.rs:1359` | `list_open_prs()` — `gh pr list` subprocess | `Action::PrsRefreshed` |

---

## Anti-patterns

> **Never do any of the following on the main thread:**
>
> - Call `std::process::Command` (git, gh, conductor, any subprocess)
> - Read large files in the render path (agent logs, workflow output)
> - Run slow or write-heavy DB queries while holding render budget
> - Use `.unwrap()` panics inside spawned threads — send an error result back instead;
>   a panic in a spawned thread cannot be caught on the main thread and will crash the TUI
