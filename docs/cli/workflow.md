# conductor workflow

<!-- Generated from the clap definitions: don't edit. Run `cargo run --bin gen-cli-docs` instead. -->

```text
Multi-step workflow engine

Usage: conductor workflow <COMMAND>

Commands:
  active                 List active workflow runs across all repos
  runs                   List workflow run history for a repository
  list                   List available workflow definitions for a repo/worktree
  run                    Run a workflow
  run-show               Show details of a workflow run
  step-log               Show the agent log of a workflow step: its final result, the last messages, or everything
  wait                   Block until a workflow run (and its child runs) finishes, stalls, waits at a gate, or times out
  run-stats              Time, review cycles, tokens and cost per step for a workflow run and its child runs
  review-show            Show a review-pr run's findings, scope, reviewers and posted review
  diagram                Draw a workflow as a Mermaid flowchart (or its graph as JSON)
  validate               Validate a workflow definition (agents, schemas, scripts, gate types, variables)
  resume                 Resume a failed or stalled workflow run
  cancel                 Cancel a running or waiting workflow
  pause                  Pause a workflow run at its next step: the step that runs finishes first, then the run waits, paused, and its process ends. `workflow resume` goes on from the next step
  dismiss                Dismiss an ended workflow run so lists that leave out dismissed runs drop it (`--undo` to clear)
  gate-approve           Approve a pending human gate
  gate-reject            Reject a pending human gate (fails the workflow, unless the gate has `on_reject = continue`)
  gate-feedback          Provide feedback and approve a pending human gate
  purge                  Delete completed, failed, stopped and cancelled workflow runs, or only the runs named with `--run`
  template-list          List available workflow templates (built-in scaffolding)
  template-show          Show details of a workflow template
  from-template          Scaffold a new workflow from a built-in template (agent-assisted)
  upgrade-from-template  Upgrade a workflow to match a newer template version (agent-assisted)
  help                   Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help
```

## conductor workflow active

```text
List active workflow runs across all repos

Usage: conductor workflow active [OPTIONS]

Options:
      --json
          Print JSON: the active `runs`, each with what it waits on in `wait`, and the runs in `pending_usage_resumes`, which go on after a usage reset

  -h, --help
          Print help
```

## conductor workflow runs

```text
List workflow run history for a repository

Usage: conductor workflow runs [OPTIONS] <REPO> [WORKTREE]

Arguments:
  <REPO>
          Repository slug

  [WORKTREE]
          Filter by worktree slug, branch or path

Options:
      --exclude-dismissed
          Leave out runs dismissed with `conductor workflow dismiss`

  -h, --help
          Print help
```

## conductor workflow list

```text
List available workflow definitions for a repo/worktree

Usage: conductor workflow list [OPTIONS] [REPO] [WORKTREE]

Arguments:
  [REPO]
          Repo slug (required unless --path is given)

  [WORKTREE]
          Worktree slug, branch or path (required unless --path is given)

Options:
      --path <PATH>
          Path to a repo root directory; skips DB lookup

  -h, --help
          Print help
```

## conductor workflow run

```text
Run a workflow

Usage: conductor workflow run [OPTIONS] <NAME> [REPO] [WORKTREE]

Arguments:
  <NAME>
          Workflow name (must match a .conductor/workflows/<name>.wf file)

  [REPO]
          Repo slug. With <WORKTREE> also left out and no --pr, --repo, --workflow-run or --ticket, defaults to the repo of the worktree holding the current directory

  [WORKTREE]
          Worktree slug, branch or path. With <REPO> also left out and no --pr, --repo, --workflow-run or --ticket, defaults to the worktree holding the current directory

Options:
      --pr <PR>
          Run the workflow against a GitHub PR URL or `owner/repo#N` (e.g. https://github.com/owner/repo/pull/123); with a registered repo given first, also a bare number, which runs on the PR's linked worktree

      --repo <REPO_FLAG>
          Run a repo-targeted workflow without a worktree (conflicts with positional repo/worktree and --pr). With --ticket, names the ticket's repo instead

      --workflow-run <WORKFLOW_RUN>
          Run the workflow targeting a prior workflow run (e.g. for postmortem workflows)

      --ticket <TICKET>
          Run the workflow against a ticket, with no worktree: a ULID, `#N`, `N` or `<repo>#N`. A bare number uses --repo or the current directory's repo. To run on a worktree with its ticket, link them (`conductor tickets link <ticket> <repo> <worktree>`) and pass the worktree instead

      --model <MODEL>
          Model to use for agent steps

      --dry-run
          Dry-run mode: show what would be committed without doing it

      --no-fail-fast
          Continue past step failures

      --step-timeout-secs <STEP_TIMEOUT_SECS>
          Step timeout in seconds (default: 43200 = 12 hours)

          [default: 43200]

      --input <KEY=VALUE>
          Input variables (key=value pairs)

      --background
          Run the workflow in the background: print the run ID and exit immediately

      --wait
          Start the run in the background, print its ID, then wait on it like `conductor workflow wait` (same output and exit codes; 71 when usage admission refuses)

      --timeout <TIMEOUT>
          With --wait: give up after this many seconds (default: wait until finished or stalled)

      --stall-after <STALL_AFTER>
          With --wait: report a stall when a non-terminal run shows no lease or step activity for this many seconds (default: 2x the engine lease TTL)

      --through-gates
          With --wait: keep waiting while a gate waits for a person, instead of returning with exit code 4

      --json
          With --wait: print the run ID line and the summary as JSON

      --plugin-dir <PLUGIN_DIRS>
          Additional plugin directories to pass to agent sessions (appended to repo-level plugin_dirs)

      --force
          Start even if the usage admission check refuses (recorded on the run)

  -h, --help
          Print help

Examples:
  conductor workflow run ticket-to-pr my-repo my-worktree
  conductor workflow run ticket-to-pr   (from inside a conductor worktree: runs on that worktree)
  conductor workflow run ticket-to-pr my-repo my-worktree --input key=value
  conductor workflow run draft-release-notes --pr https://github.com/org/repo/pull/42
  conductor workflow run publish-docs --pr org/repo#42 --input force=true
  conductor workflow run draft-release-notes --repo my-repo
  conductor workflow run workflow-postmortem --workflow-run 01ABC123
  conductor workflow run ticket-to-pr --ticket 01KKFYDVE7F0X5KPR9Q7CX6SJ3
  conductor workflow run ticket-to-pr --ticket '#42' --repo my-repo
  conductor workflow run ticket-to-pr --ticket my-repo#42
  conductor workflow run review-pr my-repo --pr 42 --background
  conductor workflow run ticket-to-pr my-repo my-worktree --wait --json

--wait prints the run ID on its first line (`run_id: <id>`, or `{"run_id":"<id>"}` with
--json), then waits like `conductor workflow wait <id>` and exits with its code: 0 completed,
1 failed or cancelled, 2 timeout, 3 stalled, 4 waiting at a gate. A usage admission refusal
exits 71 before any run exists; any other failure before the run ID line exits 1.
Interrupting --wait leaves the run going.
```

## conductor workflow run-show

```text
Show details of a workflow run

Usage: conductor workflow run-show [OPTIONS] <ID>

Arguments:
  <ID>
          Workflow run ID

Options:
      --json
          Print the run as JSON, with its `steps`; each running or waiting one has its `pool`

  -h, --help
          Print help
```

## conductor workflow step-log

```text
Show the agent log of a workflow step: its final result, the last messages, or everything

Usage: conductor workflow step-log [OPTIONS] <RUN_ID> <STEP_NAME>

Arguments:
  <RUN_ID>
          Workflow run ID

  <STEP_NAME>
          Step name (as shown by run-show)

Options:
      --mode <MODE>
          What to show: result (final message), tail (last messages), full (whole log), prompt (the prompt the agent was given) or timeline (its text updates and commands with their durations)

          [default: result]

      --lines <LINES>
          Number of messages for --mode tail (default 20, max 200)

  -h, --help
          Print help

Example:
  conductor workflow step-log <run-id> plan
  conductor workflow step-log <run-id> plan --mode tail --lines 50
  conductor workflow step-log <run-id> plan --mode prompt
  conductor workflow step-log <run-id> plan --mode timeline
```

## conductor workflow wait

```text
Block until a workflow run (and its child runs) finishes, stalls, waits at a gate, or times out

Usage: conductor workflow wait [OPTIONS] <ID>

Arguments:
  <ID>
          Workflow run ID

Options:
      --timeout <TIMEOUT>
          Give up after this many seconds (default: wait until finished or stalled)

      --stall-after <STALL_AFTER>
          Report a stall when a non-terminal run shows no lease or step activity for this many seconds (default: 2x the engine lease TTL)

      --through-gates
          Keep waiting while a gate waits for a person, instead of returning with exit code 4

      --json
          Print the summary as JSON

  -h, --help
          Print help

Exit codes:
  0  run completed
  1  run failed or was cancelled
  2  timeout (the run is still going)
  3  stalled (no lease or step activity for --stall-after seconds; the run has not necessarily ended)
  4  waiting at a gate (in the run or a child run)

Exits 2, 3 and 4 do not mean the run ended. Wait again, or check `conductor workflow active` before resuming or starting work that conflicts with the run. With --json, a stall carries stall_reason, last_signal_age_secs, lease_age_secs and step_activity_age_secs.

A finished review-pr run, or the newest review-pr run below the run once it has finished, adds a `review:` line, e.g. `review: changes requested, 2 blocking findings`, and with --json a `review` object: run_id, pr_number, commit, approved, event (APPROVE, COMMENT or REQUEST_CHANGES; null when nothing was posted) and blocking (file, line, reviewer, text). A review that asks for changes still exits 0.

Example:
  conductor workflow wait <run-id> --timeout 3600 --json
```

## conductor workflow run-stats

```text
Time, review cycles, tokens and cost per step for a workflow run and its child runs

Usage: conductor workflow run-stats [OPTIONS] <RUN_IDS>...

Arguments:
  <RUN_IDS>...
          Workflow run ID(s); several are combined into one report (e.g. a ticket-to-pr run and its follow-up iterate-pr run)

Options:
      --compare <COMPARE>...
          Run ID(s) to compare against, side by side (several are combined)

      --json
          Print JSON instead of text

  -h, --help
          Print help

Examples:
  conductor workflow run-stats <run-id>
  conductor workflow run-stats <ticket-to-pr-id> <iterate-pr-id>
  conductor workflow run-stats <run-id> --compare <other-run-id> --json
```

## conductor workflow review-show

```text
Show a review-pr run's findings, scope, reviewers and posted review

Usage: conductor workflow review-show [OPTIONS] [RUN_ID]

Arguments:
  [RUN_ID]
          review-pr run ID, or a parent ticket-to-pr / iterate-pr run ID (its latest review)

Options:
      --repo <REPO>
          Repo slug; with --pr, shows the latest review-pr run for that PR

      --pr <PR>
          PR number (requires --repo)

      --json
          Print JSON instead of text

  -h, --help
          Print help

Examples:
  conductor workflow review-show <review-run-id>
  conductor workflow review-show <ticket-to-pr-or-iterate-pr-id>   # its latest review
  conductor workflow review-show --repo my-repo --pr 123 --json
```

## conductor workflow diagram

```text
Draw a workflow as a Mermaid flowchart (or its graph as JSON)

Resolves <NAME> as `workflow validate` and `workflow run` do: the worktree, the repo's .conductor/workflows/, then the pinned pipeline base. It validates the workflow first and marks the steps with errors. It exits 0 when it drew a diagram, errors included, and non-zero when the workflow doesn't resolve or parse, or --focus names no step.

Usage: conductor workflow diagram [OPTIONS] [NAME] [REPO] [WORKTREE]

Arguments:
  [NAME]
          Workflow name (required unless --file or --template-file is set)

  [REPO]
          Repo slug (optional; auto-detected from CWD when omitted). Alone, it means the repo's main checkout

  [WORKTREE]
          Worktree slug, branch or path (optional; auto-detected from CWD when omitted)

Options:
      --depth <DEPTH>
          Levels of `call workflow` to draw as the child's own graph; 0 draws each as one node

          [default: 0]

      --collapse-do
          Draw each plain `do { … }` block as one node

      --focus <STEP>
          Draw only this step and what it contains: a step name, or a block's id as the diagram shows it

      --format <FORMAT>
          Output format

          Possible values:
          - mermaid: A Mermaid flowchart
          - json:    The workflow graph as JSON

          [default: mermaid]

      --file <PATH>
          Draw this .wf file instead of a workflow by name

      --template-file <PATH>
          Draw the body of this .wft workflow template

      --no-validate
          Don't validate first, so no step is marked with errors

  -h, --help
          Print help (see a summary with '-h')

Examples:
  conductor workflow diagram review-pr conductor-ai
  conductor workflow diagram ticket-to-pr --depth 1
  conductor workflow diagram review-pr --focus review-aggregator --format json
  conductor workflow diagram --file .conductor/workflows/verify.wf
  conductor workflow diagram --template-file conductor-core/templates/ticket-to-pr.wft
```

## conductor workflow validate

```text
Validate a workflow definition (agents, schemas, scripts, gate types, variables)

Usage: conductor workflow validate [OPTIONS] [NAME] [REPO] [WORKTREE]

Arguments:
  [NAME]
          Workflow name (required unless --all is set)

  [REPO]
          Repo slug (optional; auto-detected from CWD when omitted: the worktree, or a registered repo's main checkout)

  [WORKTREE]
          Worktree slug, branch or path (optional; auto-detected from CWD when omitted)

Options:
      --all
          Validate all workflows in .conductor/workflows/

      --path <PATH>
          Directory to validate against: inside a registered worktree or repo checkout it resolves to that target; any other directory, or any directory when no database is available, is used as-is

      --templates
          Also validate the embedded workflow templates (.wft)

      --dry-run
          Also smoke-start each workflow that passes validation: a recorded engine dry run (no script step executes, gates auto-approve) that stops at the first agent step and cancels. No model calls and no side effects

      --input <KEY=VALUE>
          Input variables for the smoke run (key=value pairs)

      --json
          Print one JSON object per smoke (one per line) instead of the human output

      --base-dir <DIR>
          Use an unpacked pipeline base (a scripts/release/package-base.sh tarball extracted there) instead of the release the repo pins, whatever its version: no download and no release checksum. Same as setting CONDUCTOR_PIPELINE_BASE_DIR. A repo that pins no base is unaffected

  -h, --help
          Print help
```

## conductor workflow resume

```text
Resume a failed or stalled workflow run

Usage: conductor workflow resume [OPTIONS] <ID>

Arguments:
  <ID>
          Workflow run ID

Options:
      --from-step <FROM_STEP>
          Resume from a specific step name (re-runs from that step onward)

      --model <MODEL>
          Model override for agent steps

      --restart
          Restart a failed or stopped run from the beginning (reuse same run record; a completed run can't be restarted)

      --force
          Resume even if the usage admission check refuses (recorded on the run)

      --max-turns <N>
          Give the agent step --from-step names a limit of N turns, for each of its attempts in this run, instead of its `max_turns` in the .wf file and `[agents] max_turns`. Later steps keep their own limit. A resume without it has the usual limits again

      --after <TS>
          Wait until this time (RFC 3339 or epoch seconds, plus a little jitter), then resume the run from its failed step. This is the usage-limit waiter that `[usage] auto_resume` starts; it exits without resuming if the run was resumed, cancelled or deleted first

  -h, --help
          Print help

A child run is resumed through the root run of its tree, and --from-step then names a step of the root. A queue item's current run is resumed by the queue runner, only while the item is failed and offers a resume, and takes no --model, --max-turns, --restart or --force; see conductor queue status and conductor queue retry.

A run that failed because an agent step stopped at its turn limit twice in a row goes on with more turns for that step with --from-step <step> --max-turns N.

Examples:
  conductor workflow resume 01ABC123 --restart
  conductor workflow resume 01ABC123 --from-step run-tests
  conductor workflow resume 01ABC123 --from-step implement --max-turns 500
  # Find run IDs: conductor workflow runs my-repo
```

## conductor workflow cancel

```text
Cancel a running or waiting workflow

Usage: conductor workflow cancel <ID>

Arguments:
  <ID>
          Workflow run ID

Options:
  -h, --help
          Print help
```

## conductor workflow pause

```text
Pause a workflow run at its next step: the step that runs finishes first, then the run waits, paused, and its process ends. `workflow resume` goes on from the next step

Usage: conductor workflow pause [OPTIONS] <RUN_ID>

Arguments:
  <RUN_ID>
          Workflow run ID

Options:
      --reason <REASON>
          Why, shown with the pause

  -h, --help
          Print help

A run that waits at a gate, for a pool place or for its engine pauses at once. A gate it waits at can still be answered, and the answer counts after the resume. The pause is of the run's whole tree: a child run pauses its root. A paused run isn't a failure and asks nobody: `workflow wait` keeps waiting through it.

`conductor workflow resume <RUN_ID>` takes the pause back before it took effect, or goes on from the step the run paused before, on the conductor installed then. A queue item's paused run is resumed by the queue runner.

Examples:
  conductor workflow pause 01ABC123 --reason "upgrading conductor"
  conductor workflow resume 01ABC123
```

## conductor workflow dismiss

```text
Dismiss an ended workflow run so lists that leave out dismissed runs drop it (`--undo` to clear)

Usage: conductor workflow dismiss [OPTIONS] <RUN_ID>

Arguments:
  <RUN_ID>
          Workflow run ID

Options:
      --undo
          Clear the dismissal

  -h, --help
          Print help

Only an ended run (completed, failed, stopped, needs_resume or cancelled) can be dismissed.
The run keeps its status and history. A dismissed run can't be resumed until the dismissal is undone with --undo.
To delete a run instead, use: conductor workflow purge --run <RUN_ID>
```

## conductor workflow gate-approve

```text
Approve a pending human gate

Usage: conductor workflow gate-approve [OPTIONS] [RUN_ID]

Arguments:
  [RUN_ID]
          Workflow run ID — find it with: conductor workflow runs <repo>

Options:
      --ticket <TICKET>
          Queued ticket whose gate to answer, instead of the run ID: `<repo>#<n>`, a bare number, a ticket ULID or a queue item id. The run that holds the gate is looked up

      --step-id <STEP_ID>
          Step ID of the gate to approve (required)

      --actor <ACTOR>
          Record the action as a person's or an agent's [default: agent when CLAUDECODE=1, which Claude Code sets in its shells, else person]

  -h, --help
          Print help

A gate pauses the workflow at a checkpoint waiting for human approval.
Find the RUN_ID with: conductor workflow runs <repo>
Find the step ID with: conductor workflow run-show <RUN_ID>
For a queued ticket, give --ticket instead of RUN_ID; the step ID is `step_id` of `waiting_gate` in: conductor queue status --json
The answer is refused if that gate was already answered, even when a later gate is waiting.
```

## conductor workflow gate-reject

```text
Reject a pending human gate (fails the workflow, unless the gate has `on_reject = continue`)

Usage: conductor workflow gate-reject [OPTIONS] [RUN_ID]

Arguments:
  [RUN_ID]
          Workflow run ID — find it with: conductor workflow runs <repo>

Options:
      --ticket <TICKET>
          Queued ticket whose gate to answer, instead of the run ID: `<repo>#<n>`, a bare number, a ticket ULID or a queue item id. The run that holds the gate is looked up

      --step-id <STEP_ID>
          Step ID of the gate to reject (required)

      --feedback <FEEDBACK>
          Feedback to record with the rejection

      --actor <ACTOR>
          Record the action as a person's or an agent's [default: agent when CLAUDECODE=1, which Claude Code sets in its shells, else person]

  -h, --help
          Print help

A gate pauses the workflow at a checkpoint waiting for human approval.
A rejection fails the run, unless the gate has `on_reject = continue`: then the run goes on, and the feedback reaches its next steps (iterate-pr's review stop runs another round with it).
Find the RUN_ID with: conductor workflow runs <repo>
Find the step ID with: conductor workflow run-show <RUN_ID>
For a queued ticket, give --ticket instead of RUN_ID; the step ID is `step_id` of `waiting_gate` in: conductor queue status --json
The answer is refused if that gate was already answered, even when a later gate is waiting.
```

## conductor workflow gate-feedback

```text
Provide feedback and approve a pending human gate

Usage: conductor workflow gate-feedback [OPTIONS] <RUN_ID> <FEEDBACK>

Arguments:
  <RUN_ID>
          Workflow run ID — find it with: conductor workflow runs <repo>

  <FEEDBACK>
          Feedback text

Options:
      --step-id <STEP_ID>
          Step ID of the gate to approve (required)

      --actor <ACTOR>
          Record the action as a person's or an agent's [default: agent when CLAUDECODE=1, which Claude Code sets in its shells, else person]

  -h, --help
          Print help

A gate pauses the workflow at a checkpoint waiting for human approval.
Find the RUN_ID with: conductor workflow runs <repo>
Find the step ID with: conductor workflow run-show <RUN_ID>
The answer is refused if that gate was already answered, even when a later gate is waiting.
```

## conductor workflow purge

```text
Delete completed, failed, stopped and cancelled workflow runs, or only the runs named with `--run`

Usage: conductor workflow purge [OPTIONS]

Options:
      --repo <REPO>
          Only purge runs for this repo slug

      --status <STATUS>
          Filter by status: completed, failed, cancelled, stopped, all (default: all terminal)

      --run <RUN_ID>
          Delete only this ended run (completed, failed, stopped, needs_resume or cancelled) and its child runs. Repeat to name more runs. A live run is refused

      --dry-run
          Print what would be deleted without deleting

  -h, --help
          Print help
```

## conductor workflow template-list

```text
List available workflow templates (built-in scaffolding)

Usage: conductor workflow template-list

Options:
  -h, --help
          Print help
```

## conductor workflow template-show

```text
Show details of a workflow template

Usage: conductor workflow template-show <NAME>

Arguments:
  <NAME>
          Template name

Options:
  -h, --help
          Print help
```

## conductor workflow from-template

```text
Scaffold a new workflow from a built-in template (agent-assisted)

Usage: conductor workflow from-template <TEMPLATE> <REPO> [WORKTREE]

Arguments:
  <TEMPLATE>
          Template name (see `workflow template-list`)

  <REPO>
          Repo slug

  [WORKTREE]
          Worktree slug (optional; uses repo root if omitted)

Options:
  -h, --help
          Print help

Examples:
  conductor workflow from-template create-issue my-repo
  conductor workflow from-template create-issue my-repo my-worktree
```

## conductor workflow upgrade-from-template

```text
Upgrade a workflow to match a newer template version (agent-assisted)

Usage: conductor workflow upgrade-from-template <TEMPLATE> <REPO> [WORKTREE]

Arguments:
  <TEMPLATE>
          Template name

  <REPO>
          Repo slug

  [WORKTREE]
          Worktree slug (optional)

Options:
  -h, --help
          Print help

Examples:
  conductor workflow upgrade-from-template create-issue my-repo
```
