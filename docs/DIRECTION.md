# Conductor: Direction

**Date:** 2026-12-15 (replaces the version of 2026-04-16)

What conductor is now, and what that means for what gets built. It supersedes [VISION.md](./VISION.md), which stays as the founding design. It isn't a roadmap: priorities are the open issues and milestones.

## What conductor is

- **A personal tool.** It is open source, with no plan to promote it or build for other users. Don't add options, settings or docs for users who don't exist.
- **The pipeline is the product,** alongside the primitives underneath it (repos, worktrees, tickets, runs, the queue). Most of the work is now in the pipeline: the workflows, agents, scripts and their fixture tests, shipped to other repos as the versioned [pipeline base](../pipeline/README.md).
- **Work runs through the queue.** A milestone's tickets are queued and run one at a time, and the queue merges each approved PR. A person answers gates, signs off on pipeline changes and ships releases.

## Where things belong

- **Workflow files** (`.wf`) for order and control flow: which step runs, when, and what it is given.
- **Rust** (`conductor-core`, `conductor pipeline …`) for parsing and for decisions that need tests: review state, verify config, commit messages, queue readiness.
- **Shell** only for glue around `git` and `gh`. A script that starts making decisions moves them into Rust.
- **Agents** for judgement: planning, implementing, reviewing, verifying against the issue.

## Surfaces

- **Claude, through MCP,** is how the owner works with conductor day to day. New features for people go to MCP first.
- **The iPhone app** covers what needs a person away from the desk: gates, sign-offs, failures, the queue and run progress. `conductor-web` is the API server behind it and keeps only the routes the app uses.
- **The CLI** is for setup, scripts and the pipeline's own steps.
- **The TUI is frozen:** it builds and gets fixes, but no new features. Whether it becomes one screen of open work plus a run viewer ([#3809](https://github.com/devinrosen/conductor-ai/issues/3809)) is still open.
- **No web pages and no desktop app.** Both were removed in 0.30.0.

## How work is chosen

- **Work comes from use.** A conductor change should trace to a problem met while using it on a real ticket, in this repo or another one, not only to a postmortem of conductor running on itself. In the 45 days to 2026-12-12, 63% of agent spend went to conductor improving itself.
- **Prefer removing to adding.** A feature nobody uses is a cost on every change around it.
- **Releases are small and frequent:** a patch for fixes, a minor for a migration or a removal ([CLAUDE.md](../CLAUDE.md#choosing-the-version)).

## Library-first stays

There is no daemon. The binaries use `conductor-core` directly, SQLite in WAL mode handles concurrency, and the queue runner is a plain process. A background service comes only when a measurement calls for one. In the 45 days of runs to 2026-12-12 there was one lease failure and no database-lock failure.

## Related documents

| Doc | Role |
|---|---|
| [PHILOSOPHY.md](./PHILOSOPHY.md) | The jig metaphor: why conductor exists |
| [VISION.md](./VISION.md) | Founding design, kept as history |
| [architecture.md](./architecture.md) | Layers, crates, how a run executes |
| [queue.md](./queue.md) | The milestone queue |
| [pipeline/README.md](../pipeline/README.md) | The pipeline base |
