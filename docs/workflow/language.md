# Workflow Language Reference

The semantics of the `.wf` language, organised by construct. Each rule has a
one-line example and the engine behaviour behind it. Authors and reviewers of
workflows, scripts, agent briefs and templates should treat this as the place
to check a rule before relying on it. Changes to this directory are fact-checked
against the runkon source by the Doc Accuracy reviewer in `review-pr`, so every
rule should be traceable to source.

The engine is [runkon-flow](https://github.com/runkon/runkon), consumed from
crates.io, so the source of truth for behaviour is that crate (version pinned
in `conductor-core/Cargo.toml`). The paths below, such as `executors/script.rs`, are
inside it. [engine.md](engine.md) covers design rationale and grammar;
[structured-agent-output.md](structured-agent-output.md) covers schemas in
depth. This document covers the rules that are easy to get wrong. The
`review-workflow-semantics` agent brief (`.conductor/agents/review-workflow-semantics.md`)
carries a short copy of the rules a reviewer checks; **when a rule here
changes, change the brief in the same PR.**

Contents: [Workflow file](#workflow-file) · [Steps and names](#steps-and-names) ·
[call](#call) · [call workflow](#call-workflow) · [script](#script) ·
[gate](#gate) · [if / unless](#if--unless) · [Loops](#loops) · [do](#do) ·
[parallel](#parallel) · [foreach](#foreach) · [always](#always) ·
[output and schemas](#output-and-schemas) · [Markers](#markers) ·
[FLOW_OUTPUT](#flow_output) · [Template variables](#template-variables) ·
[Stopping a run on purpose](#stopping-a-run-on-purpose) · [Resume](#resume) · [Dry run](#dry-run) ·
[Drawing a workflow](#drawing-a-workflow) · [Checklist](#checklist)

---

## Workflow file

```
workflow iterate-pr {
  meta {
    title       = "Iterate on PR Feedback"   // display name
    description = "..."
    trigger     = "manual"                    // manual | pr | scheduled (scheduled needs every or cron)
    targets     = ["worktree"]                // optional, defaults to empty
    group       = "Development"               // UI grouping
  }
  inputs {
    pr_url    required
    auto_merge boolean                         // absent = "false", never required
    force_review default = "false"
    note      description = "Free text"          // inputs take a description
  }
  ...nodes...
}
```

- `title`, `description`, `trigger`, `targets` and `group` are all optional; `targets` defaults to empty. Valid `targets` values are `worktree`, `ticket`, `repo`, `pr` and `workflow_run` (`batch_validate.rs`).
- `trigger = "scheduled"` requires exactly one of `every = "<duration>"` or `cron = "<5-field cron>"` in `meta` (optional `timezone`), checked at parse time. Both, neither, or a schedule field on a `manual` or `pr` workflow is a parse error. runkon only parses the schedule; conductor has no scheduler and does not run scheduled workflows.
- Comments are `//` to end of line. `#` is **not** a comment; the lexer skips only `//`.
- An input with neither `required` nor `default` is required. Inputs also take `description`.
- A top-level run fills each declared `default` (and `"false"` for a `boolean` input) however it is started (CLI, MCP, web, TUI), stores the filled values on the run, and fails before creating the run if a `required` input is missing. Resume fills defaults again for runs stored without them. After the fill, a run also fails at start (before its first step, naming the workflow and the input) if an input with a `default`, or a `boolean` input, still has no value; a supplied empty string counts as a value. `conductor workflow validate --dry-run` goes through the same fill and check, and prints a `SMOKE WARN` for each script step whose `env` uses a declared input with no value.
- Input values are strings. A `boolean` input is the string `"true"` or `"false"`; only a case-insensitive `"true"` counts as true.
- Identifiers allow `[a-zA-Z0-9_-]`, so `push-and-pr` is one name.

## Steps and names

Every `call`, `script`, `call workflow` and `gate` is a **step**. A step's
**name** is its identifier (for a `gate`, its type; for a path-based agent
reference, the file stem).

- Conditions, `prior_contexts`, `foreach` options and resume all key on the name. See [if / unless](#if--unless) and [Resume](#resume).
- Give every step in a workflow a unique name. A repeated name inside one iteration is ambiguous for conditions (`if fmt-fix.changed` reads only the latest) and ties resume to occurrence order.
- The exception is a deliberate same-name step in a loop: verify.wf's stage steps and its `verify` summary run once per round of its `do … while`, and each condition reads the step that ran earlier in the same round (#4115).
- **Every key in a block must be one the construct reads** (runkon 0.14.0-alpha, #3744). An unknown key in `meta`, `call`, `call workflow`, `script`, a gate, `parallel` or one of its calls, `foreach`, `while` or `do … while` is a parse error naming the key, the construct and the keys it allows, for example ``unknown option `on_rejekt` on a human_approval gate (allowed: prompt, …)``. Before 0.14.0 such a key was silently dropped, which is how a build on runkon 0.12 ignored `on_reject = continue` (#3742). Quality gates and the other gates accept different keys.
- **A cancelled run starts no further attempt** (runkon 0.19.0-alpha, runkon/runkon#301). After each attempt of a `call`, `script`, `call workflow` or `parallel` branch, the engine checks whether the run or one of its ancestors is cancelled. If so, neither `retries` nor `on_fail` applies. An interrupted `call`, `script` or `parallel` attempt is recorded `failed`, with `step_error = "cancelled"` when the engine ends the row, even if the attempt finished after the cancel (`run_cancel_reason` in `executors/mod.rs`). `conductor workflow cancel` usually ends the row first, with its reason as the result text. There are two exceptions. A `call` with a `timeout` whose run cancel the engine saw before the attempt returned is recorded `timed_out` ("timed out after …") when the engine ends the row. A script that stops deliberately (`FLOW_STOP`) is still recorded `stopped`. Since runkon 0.24.0-alpha a cancel also stops a script that is running, in nested runs too: its process group gets SIGTERM, then SIGKILL after 10 s (runkon/runkon#429, #4291).
- **`resource = "<pool>"` counts only in the queue's runs.** It parses on `call`, `script`, `call workflow`, `parallel` and `foreach` (runkon 0.18.0-alpha) and is a parse error elsewhere. In a run that the milestone queue started, the step takes a place in that pool first, and the run is suspended while the pool is full ([Gates and slots](../queue.md#gates-and-slots)), except that a step in an `always` block, or in a child run started from one, waits inside the run's process. A run started any other way ignores it. A pool of your own is sized by `[queue.pools]` in the user's config, one place by default. The queue's pools keep the queue's own sizes: `agent` has `[queue] max_concurrent` places, `check` and each `merge:…` pool have one, and a bare `merge` has no size, so a step that names it fails with `unknown pool`. On a `call` it replaces the place in the `agent` pool, so keep it to `script` steps. A repo can give a `script` step of any workflow a pool without changing the file, with [`[step_pools]`](../../pipeline/README.md#a-pool-for-a-script-step-step_pools) in its `pipeline.toml`; a `resource` in the file wins (#4094).

## call

Runs one agent (`.conductor/agents/<name>.md`) to completion.

```
call implement { retries = 2  on_fail = diagnose  output = "task-plan"  with = ["review-diff-scope"] }
```

| Option | Meaning |
|---|---|
| `retries = N` | Retry after failure, N more attempts (default 0). A stop at the turn limit is retried at most once in a row, and only while `retries` allows it: the first goes on by itself in a new attempt, but with `retries = 0` it fails the step. A second in a row fails the step whatever is left, and a different failure in between starts the count again (see `max_turns`) |
| `on_fail = <agent>` | Run this agent if retries are exhausted. It gets `{{failed_step}}`, `{{failure_reason}}`, `{{retry_count}}`. `on_fail = continue` skips the failed step without failing the run |
| `output = "<schema>"` | Bind an output schema (see [output and schemas](#output-and-schemas)) |
| `with = [..]` | Prompt snippets from `.conductor/prompts/`, appended after variable substitution |
| `as = "<bot>"` | Run under a named GitHub App identity (`[github.apps.<name>]`); `GH_TOKEN` is injected |
| `timeout = "5m"` | Cancel the step after this duration. A timeout returns `Cancelled(Timeout)`, which skips `retries` and `on_fail` and ends the whole run Cancelled |
| `max_turns = N` | Host-enforced turn cap, ahead of `[agents] max_turns` (100), which `enforce_turn_limit = false` turns off. An attempt that reaches it stops: the first stop goes on by itself in a new attempt when the step's `retries` allow one (with `retries = 0` it fails the step), shown as "continued after N turns"; a second stop in a row fails the run with a reason that names the step, the turns, the limit and what changed in the worktree since the first stop (#4089), and the [stuck sign](../queue.md#stuck-signs) seen on the step, if any (#4090). `queue retry <ticket> --from-step <step> --max-turns N` or `workflow resume <run> --from-step <step> --max-turns N` gives that step of that run a limit of N for each of its attempts, ahead of this value; the other steps keep theirs, and a retry or resume without it gives the usual limit again. See [docs/queue.md](../queue.md#a-step-stopped-at-its-turn-limit) |
| `optional = true` | Record the step `skipped`, instead of failing, when no agent file of that name exists in any layer (see [Optional calls](#optional-calls-and-hooks)) |
| `require_output = bool` | Fail the step when the agent ends without a parseable FLOW_OUTPUT. Only matters for an agent **without** a schema (default `false`). A schema'd agent whose block is missing, invalid or fails validation fails the step whatever this says, after in-session correction attempts |

- A schema-less agent that omits FLOW_OUTPUT records no markers and an empty context. That is not an error unless `require_output` is set. A schema'd agent that omits it, or prints an invalid or non-validating block, fails the step after correction attempts. Behind it: `executors/call.rs` and the executors crate's `output.rs` (`interpret_agent_output`) and `correction.rs`.
- While an agent step runs, `conductor_get_run` shows its current command, the agent's latest text update and the share of time spent in commands. `conductor_get_step_log` with `mode=timeline` (or `conductor workflow step-log <run> <step> --mode timeline`) shows the whole timeline of a running or finished step: each text update with the commands that followed and how long each took, except that successful commands under 1s are only counted (`+ N more under 1s`). Calls that overlap are marked `(in parallel)` and counted once in the totals; they may wait for each other, which the log doesn't show.
- An agent that works through a list can report progress by starting a Bash command with the line `echo '[PROGRESS] n/m <item>: <status>'` (`n` at most `m`), one line per item. Conductor reads it from the command when the command starts, and shows the latest count and the items as provisional. Only an `echo` of quoted text at the start of a line counts, not what a command prints. The line also counts as plain message text, but don't ask for that: a message can be logged as reworded thinking, and the line is then lost. The engine never reads these lines: they set no marker and no condition sees them.
- `call a { as = "reviewer" }` makes every `gh` call in that agent run as the bot.
- An agent can't push to GitHub by default (#4786): push in a `script` step. A repo names the agents that have to push in `[agents] can_push` ([pipeline/README.md](../../pipeline/README.md#pushing-to-github)).

## call workflow

Runs another workflow as a step. Written `call workflow <name>`.

```
call workflow test-coverage { inputs { pr_url = "{{pr_url}}" } }
```

- The child needs every `required` input; its `default`s fill the rest. Values support `{{variable}}`.
- The child's **final** step's markers and context become the step's output in the parent: `if rebase-worktree.pulled_new_commits` reads the child's last markers, under the step name `rebase-worktree`. A marker that only a non-final child step emits (rebase-worktree's `has_conflicts` comes from `check-mergeability`; when it is emitted, `sync-with-base` always runs after it (and `push` unless the branch is already up to date), so it is not the last step) is not visible under the child's name; read it by the child step's name instead (`if check-mergeability.has_conflicts`) (#3536).
- The step is not opaque. The parent also receives every child step's result, so `if <child-step>.marker` works (iterate-pr relies on this for `review-aggregator`), and every child context entry, which shows up in `prior_contexts`, `prior_output` and exported variables (`record_child_success` in `executors/call_workflow.rs`).
- A child that [stopped on purpose](#stopping-a-run-on-purpose) stops the parent with the child's reason, and the call step is recorded `stopped`. `on_child_stop = continue` instead records the step `skipped`, with the child's reason in its result text, and the parent goes on: `call workflow verify-and-merge { on_child_stop = continue }`. A stopped child is never retried and `on_fail` doesn't apply to it (runkon 0.15.0-alpha, #3747).
- A child failure fails the parent step; `retries` re-runs the whole child, then `on_fail` applies. A child that has to tell its caller the work failed should **fail**, as verify.wf does through `fail-verify`, rather than emit a marker the caller branches on: a failure works whatever the child's last step is, so a repo's replacement of the child needs no marker of its own.
- The call also appends its **own** summary entry to the parent's `prior_contexts`, after the child's entries, under the child workflow's name (`verify` for `call workflow verify`), with the child's final context and **no `structured_output`**. A script that takes the last `prior_contexts` entry for a name a child step shares (pr-body.sh and `verify`) must skip that entry, by preferring the last one with structured output. In `step_results` the child's name first maps to the child's final markers, and then each child step's result is stored over it, so a child step named like its workflow wins for `if <name>.<marker>`.
- A gate inside a child blocks the parent, shown as a gate on the parent.
- Depth limit is 5; a circular reference fails validation. Behind it: `executors/call_workflow.rs`.
- The persisted step row is named `workflow:<name>` (`call_workflow.rs`), and resume matches saved rows on that name. The parent's `step_results` use the bare child name, so `if <name>.<marker>` reads the child's final markers under the bare name, as above. Two `call workflow review-pr` in one iteration collide (runkon/runkon#108, conductor #3118).
- `optional = true` makes the call a hook point: see [Optional calls](#optional-calls-and-hooks).

## Optional calls and hooks

`call <agent> { optional = true }` and `call workflow <name> { optional = true }` (runkon 0.12) are the language's extension points. When the target exists in no layer (the worktree, the repo, then the pinned pipeline base), the step is recorded `skipped` and the run continues; when it exists, it runs like any other call, with its `retries`, `output` and the rest.

- **Existence is checked when the step is reached**, and again on resume. A repo can add the hook file between a run and its resume.
- **Only "not found" skips.** A hook file that exists but doesn't parse, escapes its root or fails validation fails the step. A present target is fully validated, so a broken hook can't hide behind `optional`.
- `optional` is a parse error on any other construct (`script`, `gate`, `parallel` members that aren't calls, and so on).
- Static validation (`conductor workflow validate`) lists a target no layer has as **info**, never an error: `optional workflow 'hook-after-pr' not found; the call will be skipped`. A misspelled hook name shows up there. Conductor answers the existence questions through the host hooks `ChildWorkflowRunner::child_workflow_exists` and `ActionExecutor::definition_exists`; a host that implements neither can't run an optional call (runkon's defaults error, which fails the step).
- A skipped `call workflow` hook is recorded as `workflow:<target>` (a skipped `call <agent>` under the agent's name). It emits no markers, and a skipped hook has no child steps, so `if <child-step>.<marker>` on a hook's step never fires when the hook is unfilled.

### The pipeline base's hooks

The base's `ticket-to-pr`, `iterate-pr`, `quick-fix-pr`, `rebase-worktree` and `review-pr` call these optional workflows; its `release` workflow has five more, `hook-release-check`, `hook-release-test`, `hook-release-version`, `hook-release-ci` and `hook-release-after-merge`, described in [pipeline/README.md](../../pipeline/README.md#release-workflow). The base ships none of them; a repo fills one by adding `.conductor/workflows/<hook>.wf`, which shadows nothing and needs no copy of the base workflow.

| Hook | Where | Inputs |
|---|---|---|
| `hook-before-push` | `ticket-to-pr`, `iterate-pr` and `quick-fix-pr`'s first push (before `push-and-pr`), after `lint-fix` and `fmt-fix`, just before the push | the caller values (`pr_number`, `pr_url`, `head_sha`, the verify and review results, `pr_created`), from a `hook-context` step; see [pipeline/README.md](../../pipeline/README.md#caller-values); the child also gets the host variables such as `{{feature_base_branch}}` |
| `hook-before-push-review` | `quick-fix-pr`'s second push, in the review-fix block. A separate hook because two same-named calls in one workflow collide; a repo's file can just `call workflow hook-before-push` | the caller values |
| `hook-after-rebase` | `rebase-worktree` (which `iterate-pr` calls each cycle), inside `unless sync-with-base.is_up_to_date`: after `sync-with-base` and the conditional `resolve-conflicts`, just before the `push`. Called with `optional = true` and no `on_fail`, so a failing hook stops the run before the push | none; the child gets only the host variables such as `{{feature_base_branch}}` |
| `hook-after-pr` | end of `ticket-to-pr`'s success path, after `iterate-pr` (and the merge, with `auto_merge`) | the caller values |
| `hook-after-pr-opened` | `ticket-to-pr` and `quick-fix-pr`, right after `push-and-pr` opens the PR (first step inside `unless push-and-pr.no_changes`), before the first review. Unlike `hook-after-pr`, which runs at the end of `ticket-to-pr` after review and any merge | the caller values, including `pr_number`, `pr_url` and `pr_created` (`true` when this run's `push-and-pr` created the PR, `false` when it was already open), so a hook can act only on a new PR |
| `hook-after-iterate` | end of `iterate-pr`, after the review loop settles; last step of `quick-fix-pr`'s review handling. Runs on every `iterate-pr` run, so twice in a `ticket-to-pr` run with `auto_merge` that pulls new commits | the caller values |
| `hook-at-start` | `ticket-to-pr`, once, after `qualify-ticket` and before `plan`; the start of a hand-run `iterate-pr`, before the `do` loop, under `unless skip_start_hook` (`ticket-to-pr` and `verify-and-merge` pass `skip_start_hook = "true"` to the `iterate-pr` they call). Called with `optional = true` and `on_fail = continue`, so a failing hook is recorded `failed`; a hook that must block ends with a `FLOW_STOP:` script, which stops the run (#3879). Preceded by a `hook-context-start` step | the caller values, plus `ticket_id`, `ticket_source_type`, `ticket_source_id`, `base_branch` (each `""` when the run has none), `caller` (`ticket-to-pr` or `iterate-pr`) and the run's inputs (`qualify`, `auto_merge`; `force_review`, `plan_decisions`, `max_review_rounds`) |
| `hook-before-review` | `review-pr`, after the setup and detect steps and just before the base reviewers' `parallel` | `base_branch`, `scope`, `since`, `scope_paths` (the JSON array of files an incremental review is limited to; see [pipeline/README.md](../../pipeline/README.md#re-review-after-a-conflict)) |
| `hook-reviewers` | `review-pr`, after the base reviewers' `parallel` and before `fetch-pr-replies`; skipped (`unless select-reviewers.skip_hooks`) in a disputed-only re-review that selects only base reviewers (#3720) | `base_branch`, `scope`, `since`, `scope_paths`, `previous_round`, `user_decisions`, `only_reviewers` (the selected reviewer steps, comma-separated, in a disputed-only re-review; "" otherwise) |

- A child doesn't see the parent's variables or step exports, only what `inputs` passes. A `hook-reviewers` workflow therefore declares all seven inputs, and `hook-before-review` its four (`default = ""`), so the shared `review-diff-scope` prompt and its detect scripts can use them.
- **Reviewer convention.** `aggregate-reviews.sh` treats every step named `review-*` as a reviewer, except `review-reply-check` and `review-aggregator`, plus `validate-workflows`. A reviewer a hook adds must be named `review-<something>` and emit the `review-findings` schema; its output is read from the parent's `prior_contexts`, where a child's step contexts appear under their own names. A step that isn't a reviewer must not be named `review-*` in `review-pr` or its hooks: its output would be read as a review, and an unreadable one blocks the PR. A call's step name is its agent's name (`as` sets the bot identity and doesn't rename it), so a hook's reviewer agent must itself be named `review-*`. `conductor workflow validate` enforces this in workflows named `review-pr`, `hook-reviewers` and `hook-before-review` (so it also runs in review-pr's `validate-workflows` step and CI's Validate Workflows): a call that emits `review-findings`, or calls a `review-*` agent, under a step name that doesn't start with `review-` is an error, because its findings would be dropped; calls named `review-reply-check` or `review-aggregator` are exempt (no error, and no missing-schema warning, whatever they emit); the check doesn't special-case `validate-workflows`, a conductor-ai script step; a `review-*` call without the `review-findings` schema is a warning. A `review-*` step in `hook-before-review` that emits `review-findings` therefore makes the verdict depend on the hook (use `file: ""` so the finding isn't carried over to the next round). The aggregator names an unlisted reviewer from its step name (`review-db-migrations` is "DB Migrations") and labels its off-diff findings `enhancement`. A reviewer can rule on its own blocking findings of the previous round in the schema's optional `previous` list (`file`, `line`, `status` `resolved` or `open`, `reason`); without a ruling, `review-reply-check` decides whether such a finding is settled (#4689, [pipeline/README.md](../../pipeline/README.md#rulings)).
- **Declared reviewers** (#3899). `[[review.reviewers]]` in `.conductor/pipeline.toml` declares the paths that trigger a hook reviewer, and the base script `detect-declared-reviewers.sh` sets `run_<agent>` (each `-` as `_`) for each one to run. The call stays static in `hook-reviewers`, guarded by that marker. Inside its `parallel` block that is `call review-x { retries = 1  if = "detect-declared-reviewers.run_review_x" }`; a `call` outside a `parallel` block takes no `if` key, so guard it with `if detect-declared-reviewers.run_review_x { call review-x { retries = 1 } }`. `conductor workflow validate` checks both directions: a declared reviewer with no call guarded by its own marker (the call's `if` or an enclosing `if` block; `unless` doesn't count), and a call guarded by one of that script's markers that isn't declared or uses another reviewer's marker, are errors naming the agent. They are reported on `hook-reviewers`, or on `review-pr` when the hook isn't validated with it or doesn't exist. The step is recognised by its script, so it may have another name. See [pipeline/README.md](../../pipeline/README.md#reviewers-triggered-by-paths-reviewreviewers).
- Put `retries` on the reviewer calls inside the hook, not on the hook call.

## script

Runs a shell command with no model call.

```
script review-scope {
  run     = ".conductor/scripts/review-scope.sh"
  env     = { PR_NUMBER = "{{pr_number}}"  PRIOR_OUTPUT = "{{prior_output}}" }  // no commas between entries
  timeout = 600
}
```

| Option | Meaning |
|---|---|
| `run` | Script path, `{{variable}}` allowed. `conductor workflow validate` and the run look the script up alike: in the worktree, then the repo, then the pinned pipeline base, each followed by its `.conductor/scripts`. `~/.claude/skills/` isn't searched. A name with a `/` and no ending (`.conductor/scripts/detect`) also finds the one file with a script ending (`detect.sh`), from runkon's list plus the repo's [`[scripts] extensions`](../../pipeline/README.md#more-script-extensions-scripts-extensions); two such files in one folder are an error. A value that looks like a script path but has no file is an error. Anything else, such as `make check`, is left to the shell and isn't checked, and neither is a `run` with a `{{variable}}`. The step runs as `sh -c` with the worktree as cwd |
| `env = { K = "v" }` | Environment for the script; values substitute `{{variable}}` from the raw (not shell-quoted) variable map. A value that uses a required, defaulted or boolean input missing at start fails the run at start (conductor's check first, then the engine's). Security-sensitive names are ignored |
| `timeout = N` | **Seconds** (a number, unlike a `call`'s `"5m"`). The script's whole process group is stopped as on a cancel (SIGTERM, then SIGKILL after 10 s), not only its shell, and the step is recorded `Failed` ("timed out after Ns") |
| `retries = N` | A failing script (non-zero exit, timeout or unparseable FLOW_OUTPUT) is retried up to N more times; each attempt is its own step row. A retried script repeats its side effects. `review-pr.wf`'s `resolve-pr-base { retries = 1 }` retries |
| `on_fail` | After the last failed attempt, `on_fail = <agent>` runs with `{{failed_step}}`, `{{failure_reason}}` and `{{retry_count}}`. `on_fail = continue` skips the failed step without failing the run |
| `as = "<bot>"` | Injects that identity's token as `GH_TOKEN` |

Rules, from `executors/script.rs` and `prompt_builder.rs`:

- The script runs as `sh -c` in the worktree with stdin closed. Every run input already reaches it as `CONDUCTOR_<NAME>`, plus `PATH` and `GH_TOKEN` from the provider; other values (such as `prior_output`) must come through `env`, and `DRY_RUN` reaches it only that way.
- A script and an agent's process also get `CONDUCTOR_WORKFLOW_RUN_ID`, the id of the run the step belongs to, and `CONDUCTOR_STEP`, the step's name (conductor 0.42.0). In a called workflow that is the called workflow's own run, not the caller's. Conductor's values win over an input (`workflow_run_id`) or an `env` entry of the same name, so pass another run's id under another name, as `workflow-postmortem.wf` does with `RUN_ID`. [`conductor queue pool run`](../queue.md#a-pool-place-around-a-command) finds the places its run has with them.
- Each script runs in its own process group (runkon 0.24.0-alpha), which a cancel or a timeout stops as a whole. A script can trap SIGTERM to clean up, and has 10 s for it. A process that leaves the group (`setsid`, `launchd`) isn't stopped, and neither is the script of a run whose engine process has died.
- Ctrl-C on a foreground `conductor workflow run` ends the engine but doesn't reach the script, which runs on to its end. To stop both, run `conductor workflow cancel <id>` from another terminal instead.
- The script emits its own FLOW_OUTPUT block on stdout. **A script step gets no schema-derived markers**; nothing derives them from fields. A script that wants a marker prints it in `markers`. A `.conductor/schemas/*.yaml` named after a script's output documents its contract only (for example `review-aggregator.yaml` for `aggregate-reviews.sh`); renaming a field there changes nothing at run time.
- Each attempt keeps a script log: its stderr and any stdout outside the FLOW_OUTPUT block, about 64 KiB with the oldest bytes dropped. It is written to `~/.conductor/workflow-logs/<run>/scripts/<step>-<iteration>-<step id>.log` and recorded in the step row's `output_file`. The path is recorded when the attempt starts, the file is created on the script's first output, and the path is cleared when the attempt ends without any. Read the log with `conductor_get_step_log` or `conductor workflow step-log`, which answer `has no log yet: it is still running` for a running script that has written nothing; `conductor_get_run` shows the last few stderr lines under each script step, completed ones included. `step-log` also prints the step's stored FLOW_OUTPUT `context` and `markers` after the log (or after the no-log note), except in `full` mode when a log exists, which stays the raw file. A script that writes only FLOW_OUTPUT therefore still shows its output. Logs are not deleted with the run.
- A script can say what it is doing with a line on stdout or stderr such as `<<<PROGRESS>>> {"doing": "UI tests", "done": 43, "total": 74}` (conductor 0.43.0). The marker must be at the very start of the line, and the line at most 1024 bytes. `doing` is required and cut to 200 characters; `done` and `total` are optional whole numbers. A valid line is left out of the output and the script log; a malformed one is ordinary output and never fails the step. The latest one is stored at most every 2 s, and a retry or a resume starts without any.
- Progress is for display only: it sets no marker and no condition sees it. It shows as `UI tests · 43 of 74` with the time of the last output in `conductor workflow run-show`, `conductor queue status`, the TUI, `conductor_get_run` and `conductor_list_runs`, and as `progress` and `last_output_at` in the JSON and the API. It has one other effect: a script that has reported progress is judged by it, not by its output. When its progress stands still past its step's limit it can be reported as [stalled](../queue.md#slow-and-stalled-steps), even while it prints, so one that reports it should report it again as it moves (#4616).
- A script step also gets `RUNKON_EVENT`, the path of a command it calls to report events (conductor 0.54.0, #4616). Call it through a function, so the script works the same without it (an older conductor, a run by hand):

  ```sh
  event() { "${RUNKON_EVENT:-true}" "$@"; }
  event progress "UI tests" 43 74                           # the same as a <<<PROGRESS>>> line
  event wait person "Allow access in the dialog on this Mac" # a person must do something
  event wait quiet "CI checks" --until 20m                   # it waits, and nobody needs to act
  event wait clear                                           # it works again
  ```

  - `wait person` says that the script waits for a person to do something conductor can't see, such as a dialog on the Mac. Until the script clears it or the step ends, the step is neither slow nor stalled, and the run, or its queue item, asks a person with the script's message: a `script_wait` request in `conductor needs-you`, the Needs-you pane and `GET /api/needs-you`, the reason the item `needs_person`, the outcome `script_waiting` (exit 14) of `conductor queue wait`, and a [`needs_you.waiting`](../notification-hooks.md) notification. Nothing in conductor answers it: the script goes on once the person has done it. It is always a person's, also in a watch mode that lets agents answer gates.
  - `wait quiet` says that the script waits for something that takes its time, such as CI. Until `--until` (a duration from now, such as `20m`, `1h30m`, or an RFC 3339 time) the step is at most slow, never stalled; after it, its progress counts from then on. Without `--until` it is at most slow until it is cleared.
  - A new `wait` replaces the one before; the same wait again (same kind, message and `until`) keeps its time, so a quiet wait re-sent with a relative `--until` is a new wait. `wait clear` ends it, and so does the end of the step. The wait shows as `script_wait` of the step in the JSON and the API, and as `waits for you: …` or `waits quietly for … until 14:20` in `run-show`, `conductor queue status` and `queue show`, the TUI and the MCP run tools.
  - The command never fails a script: outside a script step it does nothing, and a lost event exits 0 with a line on stderr. A wrong use exits 2.
  - The commands that `conductor pipeline verify` runs in a script step get the command too, each with an events file of its own, and verify passes their events on to the step: progress as its own, the waits as they are, and it clears a wait a command leaves open (conductor 0.54.0, #4760). See *Progress* in [the verify script's contract](../../pipeline/README.md#the-verify-scripts-contract).
- A failed step's error keeps the **last** 2000 characters of stderr. Capture is bounded: stdout keeps its last 1 MiB, so a FLOW_OUTPUT block cut by that cap fails to parse.
- Without a FLOW_OUTPUT block, the step has no markers and its context is stdout truncated to 2000 characters.
- With a block that does not parse (invalid JSON, a missing end marker, the one-line form `<<<FLOW_OUTPUT>>> {...}`), the **script step fails**. Agents are more lenient (see [FLOW_OUTPUT](#flow_output)).
- Extra top-level string fields in the structured output of any step (schema'd agents, scripts, child-workflow steps) become `{{name}}` variables for later steps: `{"markers": [], "context": "", "review_scope": "full"}` makes `{{review_scope}}`. Only `repo_path`, `worktree_id`, `ticket_id`, `repo_id` and `workflow_run_id` are protected; a script can overwrite `ticket_title`, `pr_number`, `feature_base_branch`, `worktree_branch` and user inputs. Exported variables persist across loop iterations, so every branch of a script should emit the field, or a stale value from the previous iteration is read.
- A non-zero exit fails the step, unless the last non-empty stderr line is `FLOW_STOP: <reason>`.
- A script that stops the run **on purpose** (a refusal, not an error) writes `FLOW_STOP: <reason>` as its **last** non-empty stderr line and exits non-zero. The step is recorded `stopped`, not `failed`, and is never retried; `on_fail` doesn't apply. See [Stopping a run on purpose](#stopping-a-run-on-purpose).

## gate

**The word after `gate` is the gate type, not a name.** It also becomes the
step's name.

```
gate human_review { prompt = "Approve the plan." timeout = "72h" on_timeout = fail }
```

`gate human_plan_decisions { ... }` would fail with `no registered GateResolver for type …`; `conductor workflow validate` now rejects unknown gate types (`batch_validate`, #3284; the incident was #3281).

There are five types:

| Type | Waits for | Options |
|---|---|---|
| `human_approval` | A person to approve or reject (CLI, TUI, web) | `prompt` |
| `human_review` | The same resolver as `human_approval`; feedback and `options` work on any gate | `prompt`, `options = step.field` |
| `pr_checks` | CI checks on the PR to pass | `timeout`, `on_timeout` |
| `pr_approval` | Approvals on the PR | `min_approvals = N` (default 1), or `mode = "review_decision"` for GitHub's branch-protection-aware `reviewDecision == APPROVED` |
| `quality_gate` | Built in to the engine: passes when the confidence of a step's output meets a threshold | `source = "<step>"`, `threshold = N`, `on_fail = fail` (used by the four `roundtable-*.wf`) |

- `timeout` is a duration string (`"2h"`); the default is 24h. `on_timeout` is `fail` (default) or `continue`. Every gate should set both on purpose.
- `timeout = none` (or `"none"`) on a `human_approval` or `human_review` gate gives it no time limit: it waits until it is answered, the run is cancelled, or its engine's lease is lost, and it still has no limit after a resume (runkon 0.17). `none` can't be combined with `on_timeout`, and is a parse error on any other gate type. Its step row stores a `NULL` `gate_timeout`, and conductor shows no deadline for it and never times it out. A gate with no `timeout` line still waits 24h, and `"0s"` is still a zero limit.
- `on_reject` is `fail` (default) or `continue`, on `human_approval` and `human_review` gates only (validation rejects it elsewhere). With `continue`, a rejection completes the gate with the `rejected` marker instead of failing the run, and the run goes on: `if <gate>.rejected { … }` runs a branch for it, and `{{<gate>.feedback}}` holds the rejection's feedback. An approval sets no marker, so `unless <gate>.rejected` is the approved branch. The marker is in the engine's step results, not in `prior_contexts`, so a script that must tell the answers apart needs a step under `if <gate>.rejected` that it can read (iterate-pr's `stop-gate-rejected`). The only way to stop such a gate's run is to cancel it (runkon 0.13.1-alpha, #3724).
- `as = "<bot>"` works on gates as on calls.
- Feedback entered on approval becomes `{{gate_feedback}}`, which is always the **most recent** gate's value. A gate decided without feedback (an approval, a rejection, a dry-run approval, or a timeout with `on_timeout = continue`) clears it, so an earlier gate's feedback does not reach steps after a later gate. When options are picked, the value is the selected option keys joined with ", ", replacing any feedback. It is stored on the gate's step row, and a resume restores it per gate, with the gate's selections.
- `{{<gate-name>.feedback}}` (for example `{{human_review.feedback}}`) reads one gate's feedback, or its joined selections, and is empty when that gate had neither. Use it when a gate's answer must survive a later gate. The gate name is its type, so two gates of the same type share it.
- A gate's `prompt` substitutes `{{name}}` variables when the gate starts: inputs, engine variables, earlier steps' FLOW_OUTPUT fields (such as `{{plan_path}}`) and gate feedback. The stored prompt and what hosts show are the resolved text. An unknown `{{name}}` stays literal.
- While a gate waits, its run's status is `waiting` and its wait (runkon's `WaitingOn`) names the gate: `person` for `human_approval`, `human_review` and custom resolver gates, `automatic` for `pr_approval` and `pr_checks`, with the run that holds the gate, the gate's name and kind, and when the wait began. It returns to `running`, or to a terminal status, after approve, reject or timeout, with the wait cleared. Since runkon 0.16 a child's wait also shows on every `running` or `waiting` ancestor: a parent that runs the child through `call workflow` is `waiting` too, with the child's wait (a person's wait over an automatic one, then the oldest), and goes back to `running` when the child's wait clears. The wait's run id names the child, so find the gate by that run and the gate name. Person requests (needs-you) and a run's waiting gates come from the gate step rows, so an inherited wait is not counted again. A live engine owns the gate's timeout, so the orphan reaper only cancels a waiting run whose engine lease has expired. `conductor workflow wait` exits 4 for a gate anywhere in the run tree.
- The wait is stored in the `blocked_on` column in the `WaitingOn` shape; values stored before runkon 0.16 (the old `BlockedOn` shape) still read. `/api` keeps `blocked_on` in the old shape (`human_approval`, `human_review`, `pr_approval`, `pr_checks`, or `gate` for any other type), and shows `null` for a wait that has no old shape. A conductor 0.33 binary sharing the database reads a new run's `blocked_on` as absent (it logs `Malformed blocked_on JSON`), so upgrade every binary together.
- `options = analyze.findings` takes a `step.field` reference to a JSON object of labels keyed by value, from a step with a schema, and offers it to the approver as choices. The step must already have a result, or the gate fails before it is created.
- Without `on_reject = continue`, a rejected gate fails the run. Conductor shows a person's rejection as [stopped](#stopping-a-run-on-purpose); a resolver's rejection (`pr_checks`, `pr_approval`) stays failed. `iterate-pr`'s review stop uses `continue`: approve accepts the findings it lists at the reviewed commit, reject with feedback runs another round with it (pipeline/README.md, "Review stop", #3721, #3724, #3853).
- In a [dry run](#dry-run) every gate except `quality_gate` is auto-approved and recorded Completed; `quality_gate` is still evaluated.
- The step name is the type, so two `gate pr_checks` in one workflow share a name.

## if / unless

```
if review-aggregator.has_review_issues { call address-reviews }
unless verify.has_failures { script push-and-pr { run = ".conductor/scripts/push-and-pr" } }
if auto_merge { gate pr_checks { timeout = "2h" } }
```

- A condition is `step.marker` or a bare boolean input. There is **no `&&`, `||`, `!` or comparison**. `unless` is the exact inverse of `if`.
- A `step.marker` condition reads **the latest result stored under that step name**, whatever its iteration. In a loop iteration where the step was skipped (by its own `if`/`unless`, or because its branch was not taken) the condition sees the previous iteration's markers. A step that has never run reads as false.
- Therefore a condition should name a step that runs earlier in the same iteration on every path that reaches the condition.
- The marker must be emitted by that step: the agent's FLOW_OUTPUT, the script's FLOW_OUTPUT or a schema's `markers:` (see [Markers](#markers)). A step-name typo in a condition fails `validate`; a marker-name typo reads as false and never errors.
- A `call workflow` step's markers are the child's final step's markers; the child's other steps can also be named (`if <child-step>.marker`).
- A schema'd agent's own printed `markers` array is ignored; markers come only from the schema's `markers:` rules, or the default markers when there are none.

Behind it: `executors/control_flow.rs`, `eval_condition`. A `step.marker` condition checks the `markers` vec in the step's latest result; a bare input does a case-insensitive `"true"` match.

## Loops

```
while review-aggregator.has_review_issues { max_iterations = 3  stuck_after = 2  on_max_iter = fail  ... }
do { max_iterations = 5  ... call verify } while verify.has_failures
```

| Option | Meaning |
|---|---|
| `max_iterations` | **Required.** Hard cap |
| `stuck_after = N` | Optional. Fail if the condition's step's marker set is identical for N consecutive iterations |
| `on_max_iter` | `fail` (default) or `continue` when the cap is reached |
| `max_cost_usd` | Optional. A cost ceiling in US dollars on what the loop spends: `8`, `"7.50"` or an input template such as `"{{budget}}"`, resolved when the loop starts; an empty value means no ceiling |
| `on_max_cost` | `fail` or `continue` when the spend reaches `max_cost_usd`; defaults to the loop's `on_max_iter` |

- `while` evaluates its condition before each iteration; `do {} while` always runs once and evaluates after.
- The condition obeys the latest-result rule above. In `do { ... } while verify.has_failures` the condition reads `verify` from the iteration that just ended, so `verify` must run in every iteration.
- A loop needs an exit marker that something can actually emit.
- `prior_contexts` includes entries from every iteration.
- A `do` without `while` is a [grouping block](#do), not a loop.
- **Cost ceiling** (runkon 0.15.0-alpha, #3747): `while review.has_issues { max_iterations = 5  max_cost_usd = 8  on_max_cost = continue  ... }`. The spend counts every step in the loop, child runs included; a step that reports no cost adds nothing. It is checked at each iteration boundary, never mid-step, so the iteration that crosses the ceiling finishes and can overshoot it; the next one doesn't start.
- With `on_max_cost = fail` the run fails with a reason giving the ceiling and the spend. With `continue` the loop ends, the loop's condition step gets the `over_budget` marker (so `if review.over_budget { … }` can follow), and a completed step row named `<step>.<marker>:over_budget` with role `loop` is recorded so a resumed run doesn't enter the loop again.
- Like `max_iterations`, a resumed loop that failed on its ceiling starts a fresh budget: only the steps that run again count. The workflow-level `max_cost_usd` header key is a separate thing.

## do

A sequential grouping block. Any node type may appear inside.

```
do { output = "review-findings"  with = ["review-diff-scope"]  call review-security  call review-style }
```

- Block-level `output` and `with` apply to every `call` inside; a call's own `output` replaces the block's, and its `with` list is appended after the block's.
- Blocks nest; the outer values are restored on exit.
- A `do` block's `output` and `with` do not reach calls inside a nested `parallel`.

## parallel

Runs `call`s concurrently in the same worktree, so they must be read-only or touch disjoint files.

```
parallel { output = "review-findings"  fail_fast = false  call review-security  call review-test-coverage { if = "detect-file-types.has_code_changes" } }
```

| Option | Meaning |
|---|---|
| `fail_fast` | Default `true`: cancel the rest when one fails |
| `min_success = N` | Minimum successes required; default all |
| `output`, `with` | Block-level, as in [do](#do) |
| per-call `retries`, `output`, `with`, `require_output` | Set on each `call` inside the block |
| per-call `if = "step.marker"` | Run that call only if the marker is set; otherwise it is recorded `skipped` |

- The block's markers are the **union** of every completed call's markers, stored under a synthetic `parallel:<ulid>` name that no condition can reference. Conditions read each call's own name. Skipped calls add none and count as successes.
- Only `call` nodes are allowed inside; use `do` or separate steps for scripts.
- Skipped steps are re-evaluated on resume; they are not treated as completed.
- A user cancel inside a branch (including a smoke stop) cancels the run: siblings stop before their next attempt and the run ends `cancelled`, not `failed`.

## foreach

Runs a child workflow once per item.

```
foreach sprint-work { over = tickets  scope = { ticket_id = "{{inputs.root_ticket_id}}" }  ordered = true  max_parallel = 3  workflow = "ticket-to-pr"  inputs = { ticket_id = "{{item.id}}" }  on_child_fail = skip_dependents }
```

- Required: `over` (`tickets`, `repos`, `workflow_runs`, `worktrees`), `max_parallel`, `workflow`.
- Optional: `scope`, `filter`, `ordered`, `on_cycle` (`fail` or `warn`), `inputs`, `on_child_fail` (`halt`, `continue`, `skip_dependents`).
- `inputs` values substitute `{{item.id}}`, `{{item.ref}}`, `{{item.<key>}}` and the parent's `{{name}}` variables for each item at dispatch time, not at parse time. An input whose whole value is one placeholder without a value (an `item.<key>` the item doesn't have, or an unset parent variable) is left out of the child's inputs, so the child's declaration decides, as in [call workflow](#template-variables) (this rule needs runkon 0.29.0-alpha, which conductor builds against from its git branch until 0.29 is published; runkon 0.28.1-alpha and older keep the text `{{name}}`); one with text around it gets that text with the placeholder empty. The child never sees the text `{{name}}`. The keys an item has depend on `over`; for `worktrees` they are `slug`, `branch`, `path`, `base_branch` (when set) and `ticket_id` (the linked ticket's ULID, absent when the worktree has no ticket). `scope = { has_ticket = true }` skips worktrees with no linked ticket, as iterate-feature.wf does; without it, a child whose `ticket_id` input was left out that way fails at dispatch with an error naming the variable (`input ticket_id has no value: {{item.ticket_id}} is not set`), instead of falling back to the parent run's ticket. A child's ticket, and its `ticket_*` variables, come from its `ticket_id` input when given, else from the parent run. A child's worktree comes from its `worktree_id` input when given and non-empty (`{{item.id}}` is the worktree id for `over = worktrees`): its working directory, repo and repo path are that worktree's, an unknown or inactive id, or a `worktree_id` input left out because its variable has no value, fails at dispatch (so an item without the key never runs in the parent's worktree), and a retargeted child does not start while its worktree has an active run. Without the input the child inherits the parent's worktree, as `call workflow` children do. With no `scope.base_branch`, `over = worktrees` lists the worktrees based on the parent run's worktree branch.
- Items are tracked in `workflow_run_step_fan_out_items`, so a resume does not re-dispatch an item already present.
- One child workflow means one ticket per worktree for `ticket-to-pr`; see engine.md#foreach for the item fields and ordering rules.

## always

Runs after the body whatever its outcome. It sees `{{workflow_status}}` (`completed`, `failed` or `stopped`). A failure inside `always` is logged but does not change the run's status.

```
always { call notify-result }
```

## output and schemas

`output = "name"` on a `call` (or a `parallel`/`do` block) binds `.conductor/schemas/name.yaml`.

- Schemas are looked up in `.conductor/workflows/<workflow>/schemas/` first, then `.conductor/schemas/`, worktree before repo.
- The engine injects the schema into the agent prompt, parses and validates the agent's FLOW_OUTPUT against it, and exposes the parsed JSON as `{{prior_output}}` to the next step.
- A step's `context` is the schema's `context` field, then `summary`, then the first string field.
- A schema file's `markers:` section derives markers from fields:

```yaml
markers:
  has_review_issues: "overall_approved == false"
  has_blocking_findings: "blocking_findings.length > 0"
```

- **These apply to agent steps.** A script step gets none ([script](#script)).
- Every agent prompt ends with a "## Template Variables" list of every variable's value, so `prior_context` and `prior_output` values are also visible there.
- Renaming or removing a field makes its marker silently stop firing; every `if` reading it then reads false.
- A schema'd agent that produces no parseable, valid block fails the step whatever `require_output` says, after correction attempts.

## Markers

A marker is a string in a step's `markers` array. It is the only thing `if`, `unless`, `while` and `do {} while` test.

- Sources: the `markers` array in the step's FLOW_OUTPUT; a schema's `markers:` rules (agents only; a `markers` array a schema'd agent prints is ignored, and with no `markers:` rules the default markers apply); the union of a `parallel` block (not addressable by name); a child workflow's last step; the engine's own markers: `rejected` on a gate with `on_reject = continue`, and `over_budget` on a loop's condition step when the loop left on its [cost ceiling](#loops) with `on_max_cost = continue`.
- A marker not emitted by any step is read as false, not as an error. Grep the producer when you add a condition.
- Text in an agent's prose never counts. The engine does not scan output text.
- A condition only sees the latest result per step name ([if / unless](#if--unless)).

## FLOW_OUTPUT

The block a step prints to hand markers, context and extra fields to the engine.

```
<<<FLOW_OUTPUT>>>
{"markers": ["has_review_issues"], "context": "Found 3 issues"}
<<<END_FLOW_OUTPUT>>>
```

- **The last block in stdout wins.** An earlier block, or one inside a quoted example, is ignored once a later one exists.
- The start marker must begin a line (optional leading whitespace) and be followed by `{`, `[` or a code fence on the next line. The end marker must also begin a line. A marker mentioned mid-line in prose, a shell command or a JSON string is ignored.
- Use the three-line form. The one-line form `<<<FLOW_OUTPUT>>> {...}` with no end marker is not parsed.
- A code fence around the JSON is tolerated; trailing commas and some bad escapes are repaired.
- Invalid JSON: for a schema-less **agent** step it yields no markers and is logged, not failed (unless `require_output` is set; a schema'd agent fails after correction attempts); for a **script** step the step fails.
- `markers` is a string array, `context` a string; other top-level string fields are extras (see [script](#script)).
- Build script output with `jq -n --arg` rather than interpolating into a heredoc, since quotes and newlines in `"context": "$var"` break the JSON.
- Behind it: `helpers.rs::parse_flow_output`, `find_flow_output_block`.

## Template variables

`{{name}}` is substituted in agent prompts, in `script` `run` and `env` values, in gate prompts, in `call workflow` `inputs`, and in `foreach` `inputs`. A name without a value:

- is stripped (becomes empty) in agent prompts and in script `run`/`env`;
- in `call workflow`/`foreach` `inputs`, from runkon 0.29.0-alpha (conductor builds against its git branch until 0.29 is published; 0.28.1-alpha and older keep the literal text), leaves out an input whose whole value is that one placeholder (`scope = "{{review_scope}}"`), so the child's declaration decides as if the caller hadn't passed it: its `default`, `false` for a boolean, no value, or for a `required` input the error `child workflow 'review-pr': required input 'scope' has no value: {{review_scope}} is not set in the parent`. Conductor refuses a child whose `worktree_id` or `ticket_id` input was left out, so it never runs in the parent's worktree or on the parent's ticket by mistake. An input with text around the placeholder gets the text with the placeholder empty (`"for {{review_scope}}"` gives `for `). A variable set to empty text is a value, and is passed as `""` (runkon 0.29, runkon#508);
- stays literal in gate prompts.

So a script never sees the text `{{name}}` for a variable without a value: empty means "not set", and a script doesn't check a value for `{{`, which real text (an earlier step's context, a report) may well contain. Before runkon 0.29 the text `{{name}}` reached a child workflow's inputs, and through them its scripts; a repo's own script that still checks for it keeps working, since the check never matches. `.conductor/tests/test-no-placeholder-checks.sh` fails for a base script that compares a value with `{{`, unless a `# {{ arrives:` comment above it says where such text comes from.

A `{{` is a placeholder only when the text up to the next `}}`, with spaces and tabs trimmed, is a variable name: `[A-Za-z_][A-Za-z0-9_.-]*`. So `{{ name }}` resolves, and anything else (`{{...}}`, `{{<gate>.feedback}}`, a lone `{{`) is kept literally, in every path above. A literal `{{` in prose therefore no longer swallows the text up to the next `}}` (it did before runkon 0.11, #3339), and `conductor workflow validate` has no warning for it. `conductor workflow step-log <run> <step> --mode prompt` shows the stored prompt with its length.

`{{#if name}} … {{else}} … {{/if}}` is a conditional block in every path. It nests; the first part shows when the variable is set and non-empty, the `{{else}}` part (optional) otherwise. An unknown name is false, and unbalanced tags are kept literally. For example, in an agent brief:

```
{{#if gate_feedback}}
The user answered at the gate: {{gate_feedback}}
{{/if}}
```

| Variable | Holds |
|---|---|
| `{{prior_context}}` | **Only** the `context` string of the most recent step, usually a one- or two-sentence summary. Structured fields (`missing[]`, `findings[]`) are **not** in it (#3280) |
| `{{prior_output}}` | The structured JSON of the most recent completed step that has one, whatever its name; **not a lookup by name**. For a schema'd agent, its parsed output; for a script, its whole FLOW_OUTPUT object. Absent until a step produces one |
| `{{prior_output_file}}` | Never set: no step type passes an output file on to later steps. A script step records its log path in its own step row's `output_file` (what `step-log` reads), but that path deliberately feeds neither this variable nor the `output_file` field of `{{prior_contexts}}`, which is always null |
| `{{prior_contexts}}` | JSON array `[{"step","iteration","context","markers","structured_output","output_file"}, ...]` of every completed step in run order (`iteration` is 0 for steps nested in `if`, `unless` or `do`, even inside a loop). Repeated names are all included, never deduped, also when replayed on resume. A script picking `first` or `last` for a name sees every occurrence |
| `{{gate_feedback}}` | The most recent gate's feedback (or picked option keys); a gate decided without feedback clears it; restored per gate on resume |
| `{{<gate>.feedback}}` | One gate's feedback or joined selections, by gate name (`{{human_review.feedback}}`); empty when that gate had none |
| `{{dry_run}}` | `"true"` or `"false"` |
| `{{workflow_run_id}}` | ULID of the run |
| `{{workflow_status}}` | In `always`: `completed`, `failed` or `stopped` |
| `{{failed_step}}`, `{{failure_reason}}`, `{{retry_count}}` | In an `on_fail` agent only |
| `{{ticket_id}}`, `{{ticket_title}}`, `{{ticket_body}}`, `{{ticket_url}}`, `{{ticket_source_id}}`, `{{ticket_source_type}}`, `{{ticket_raw_json}}` | The run's target ticket |
| `{{repo_id}}`, `{{repo_name}}`, `{{repo_path}}` | The registered repo |
| `{{feature_base_branch}}` | The branch the PR targets for this run |
| `{{pr_number}}`, `{{worktree_branch}}`, `{{worktree_id}}` | The run's PR and worktree, when it has them |
| `{{<input>}}` | Any declared input, or one the run was started with |
| `{{<export>}}` | A string extra from an earlier step's structured output |
| `{{item.*}}`, `{{inputs.*}}` | In `foreach` dispatch only |

- For `repo_path`, `worktree_id`, `ticket_id` and `repo_id` the engine value overrides a workflow input of the same name; other injected defaults are overridden by an input. A top-level run refuses to start when its `ticket_id` input names another repo's ticket (a ULID or `<repo>#<n>`), or when the workflow declares `ticket_id` and the worktree is linked to another repo's ticket; a bare number always means the run's repo. It also refuses to start when the run already has a ticket (the worktree's linked ticket, `--ticket` or a queue item) and a `ticket_id` or `ticket_source_id` input names another ticket, or none; the error names both. Dry runs (however they're started, including through MCP) and child runs aren't checked. When a workflow declares `ticket_id`, a run that has a ticket and no such input gets the ticket's ULID as that input before required inputs are checked, so a workflow declaring `ticket_id required` starts on a linked worktree without `--input ticket_id`, as a smoke does; an explicit input wins. Before filling the `ticket_*` variables, a top-level run that is neither a dry run nor a smoke run re-fetches its ticket from the repo's issue source (`gh issue view` for GitHub) and saves it, so an issue edited since the last sync reaches the run and its child runs; if that fails, the run uses the stored copy and logs a warning with the reason and when that copy was synced. Exports can overwrite everything except the protected names listed under [script](#script).
- `prior_context`/`prior_output` are about *the previous step*, which in a loop or after a skipped step may not be the one you mean. Read a specific step through `prior_contexts` or have the step write a file.
- A script reads `{{prior_output}}` through `env = { PRIOR_OUTPUT = "{{prior_output}}" }`; it isn't set in the environment otherwise.
- Don't write `{{variable}}` inside instructional prose of an agent brief ("if `{{gate_feedback}}` is present…"); after substitution the sentence breaks. Use plain English and one dedicated section containing the variable, or wrap that section in `{{#if name}} … {{/if}}` so it shows only when the value exists.

## Stopping a run on purpose

A run that ends because a workflow, a script or a person decided not to go on is not a crash (#3611). Since runkon 0.15.0-alpha (#3747) the engine has a stop outcome of its own: the run ends with status `stopped` and the reason in its `error`.

```
if check-pr-ready.not_ready {
  stop "PR {{pr_number}} isn't ready to merge"
}
```

- A **`stop "reason"` statement** ends the run on purpose. `{{var}}` placeholders in the reason are substituted. Nest it in `if` / `unless` to make it conditional. It isn't allowed inside `always`.
- A **script** stops the run by exiting non-zero with `FLOW_STOP: <reason>` as the **last non-empty line of its stderr**. Only that line is checked: a marker anywhere else is ignored, and a plain non-zero exit still fails the step. Nothing may print to stderr after the marker.
- The stopping script step is recorded `stopped`, is never retried and ignores `on_fail`. The run unwinds, `always` runs with `workflow_status = "stopped"`, and the run ends `stopped` with the reason as its `error`.
- **A stop after a failure still fails.** If a step already failed earlier in the run (for example under `on_fail = continue`), a later stop ends the run `failed`.
- **Child runs:** a `call workflow` whose child stopped stops the parent with the child's reason, and the call step is recorded `stopped`. With `on_child_stop = continue` the step is recorded `skipped`, with the child's reason in its result text, and the parent goes on. See [call workflow](#call-workflow).
- **Resume** of a stopped run re-runs the stopping script step, as for a failed one, so a stop can mean "fix the cause, then resume". Resuming a parent resumes its stopped child (conductor's `find_resumable_child_run` returns stopped children) and re-runs the stopping step inside it. A `stop` statement records no step row, so a resume evaluates its condition again against the restored markers and stops again while the condition still holds: to fix the cause and resume, stop from a script instead.
- **In conductor**, `stopped` is terminal, neither success nor failure. `conductor workflow wait` reports outcome `stopped` (exit code 1), run lists in the CLI, MCP, TUI and web show it as stopped, notifications fire `workflow_run.stopped` (gated by the failure setting) with the reason, a workflow's `on_fail` hooks fire, the milestone queue parks the item with the reason (no retry), and the agent run that drives the workflow ends `cancelled` with `Workflow '<name>' stopped: <reason>`.
- **Shown as stopped, stored as failed.** A gate a person rejected (without `on_reject = continue`) stays a failure in the engine, but conductor derives a `stop_reason` from it, `rejected at <gate>: <feedback>` (or `rejected at <gate>` without feedback), and shows the run as stopped. A gate that timed out does not count, and neither does a gate its resolver rejected (`pr_checks` on red CI, `pr_approval` with changes requested, recorded as `gate_resolver:<type>`). The same holds for the legacy `conductor-stop: <reason>` last stderr line written by scripts of a pipeline base older than 0.28.0: it is not translated, the run stays `failed`, fails its parent and resumes like any failure, and conductor still shows it as stopped. The derived reason comes from the deepest failed step, following `call workflow` steps into child runs.
- **A refused run (#4077).** A stop reason that begins with `refused: ` is reserved: it marks the run *refused*, a decision such as a verify recipe's rule that verify-and-merge must not merge the PR, not a failure. Conductor reads it only on a `stopped` run (a `failed` one, a legacy `conductor-stop:` line included, is never refused), and gives the run a structured `refused: {reason}` field (the text after the prefix) in the API, `conductor workflow run-show` and `conductor_get_run`; no other run has the field. A refused run can't be resumed or restarted, by hand or through its child's ID, since it would only refuse again: the refusal names the reason, and the API answers 409 `run_not_resumable`. The milestone queue hands the item of a refused `prepare-merge` run off instead of parking it ([Finishing without merging](../queue.md#finishing-without-merging)). Don't start any other stop reason with `refused: `.
- Base and binary ship together: a conductor older than 0.28.0 running a 0.28.0 pipeline base (whose scripts write `FLOW_STOP:`) shows those refusals as plain failures.
- A script error, a crash, a timeout, a usage-limit failure and a gate timeout have no marker and stay failed.

## Resume

`conductor workflow resume <run>` (and `conductor_resume_run`) re-enters the saved definition snapshot.

- Completed steps are recorded by `(name, iteration)` and are skipped, their markers, context, gate feedback and gate selections (per gate) restored from the database. Cost is not restored (`restore_step_row` builds empty metadata). The n-th occurrence of a name matches the n-th saved row (runkon 0.7.2 and later), so a repeated name no longer skips the wrong step, though it still makes conditions ambiguous. Steps nested in `if`, `unless` or `do` have iteration 0, so the iteration part of the key doesn't distinguish them. A branch that is not taken consumes no occurrence slot, because its steps never reach the skip check (runkon-flow `src/engine.rs` `ResumeContext`, `src/executors/control_flow.rs` `execute_if`/`execute_unless`). So the same name in two mutually exclusive branches, gated on a marker that resume restores, is safe: only the branch taken counts.
- Steps skipped by a condition are re-evaluated on resume, not treated as completed.
- A step that failed, stopped (a script that wrote `FLOW_STOP:`) or was running, runs again. A resumed parent resumes its stopped child. A `stop` statement has no row, so its condition is evaluated again ([Stopping a run on purpose](#stopping-a-run-on-purpose)).
- A loop that left on its cost ceiling with `on_max_cost = continue` has a completed `<step>.<marker>:over_budget` row, so a resume doesn't enter it again; a loop that failed on its ceiling starts a fresh budget ([Loops](#loops)). A step whose effect (push, PR create, comment, commit) happened but was not recorded complete **runs again**: make those effects idempotent.
- A `completed` or `cancelled` run is final: it can't be resumed, and `--restart` is refused for it too (runkon 0.16+). Start a new run of the workflow instead. A `failed` or `stopped` run can be resumed or restarted, except a refused one, whose stop reason begins with `refused: ` ([Stopping a run on purpose](#stopping-a-run-on-purpose)). A run that is still `running` or `waiting` is resumed only when its engine died, which its expired lease shows; one that is `cancelling` isn't.
- Resuming a child run by hand resumes the root run of its tree, and `--from-step` then names a step of the root. A queue item's run is resumed by the queue runner ([Resuming a queue item's run](../queue.md#resuming-a-queue-items-run)).
- `--from-step NAME` re-runs NAME and every later step; `--restart` re-runs everything. The earlier attempt stays as history at the same positions: failed rows are kept, interrupted `running` rows become `failed`, and completed rows that are re-run become `skipped` with a "superseded" note. No row is left `pending` or `running` once the resumed run completes.
- Running subprocesses of the old run are terminated on resume.
- The snapshot is the definition at run start, so editing the `.wf` does not change a run in flight.
- `--from-step workflow:<child>` names the call's row (`workflow:<name>`, see [call workflow](#call-workflow)) and restarts that child fresh: every child at or after the step is re-created. A plain resume re-runs the failed step, so after `fail-verify.sh` it fails again, and after `lint-fix-progress.sh` it fails again only when the worktree is unchanged, for example after just installing a tool (if the worktree changed, the check passes and the loop goes on; after a stop in its third and last round, it then fails on `max_iterations`). Both name the step to resume from, by the rule below. `--from-step` takes only steps of the run being resumed, not those of its children. So after a stop in `lint-fix` or after verify's `fail-verify`, fix the cause (commit any change you make to tracked files in the worktree: a later `fmt-fix.sh` step, such as ticket-to-pr's, stops the run on uncommitted ones, and a run that never reaches one leaves them uncommitted) and resume the root run with `--from-step` set to its own step that was running when it stopped, which is the outermost call that led to the stop: `workflow:verify` for ticket-to-pr's own verify, `workflow:iterate-pr` when the stop was inside iterate-pr. That step starts fresh, even when nothing in the worktree changed, such as after installing a missing lint tool. A name the run has more than once restarts from its first occurrence. A run of `lint-fix` or `verify` itself has no such call: name its first step (`analyze-lint`, `verify-build`). A stop in one of verify's stage steps (its script exiting non-zero) needs no `--from-step`: a plain resume runs that stage again. One exception: when the stop was in verify-and-merge's `fix-failed-verification`, don't resume. That step can reset the branch to the PR head and drop committed, uncommitted and untracked changes. Instead push the fix to the PR branch and start `verify-and-merge` again as a new run; a queue item is retried with `conductor queue retry`. verify.wf's stage steps and `verify` summary repeat once per round of its loop (#4115); `--from-step verify-build` restarts from the first round.

## Dry run

`conductor workflow run <name> --dry-run`, or `conductor workflow validate --dry-run <name>` for a recorded smoke run.

- A static `conductor workflow validate` (no `--dry-run`) opens the conductor database read-only, never migrates it and skips workflow maintenance; with no usable database it checks a `--path` directory as-is (#3470). `--dry-run` opens it normally.
- Every gate except `quality_gate` is auto-approved and recorded Completed; `quality_gate` is still evaluated.
- Every script step is skipped and recorded as success with no markers or exports.
- A `call` with `can_commit = true` is told not to commit or push; `{{dry_run}}` is `"true"` for agents; a script sees `DRY_RUN` only through its `env`.
- `always` runs normally.
- `validate --dry-run` additionally cancels at the first agent step.
- A passing `validate --dry-run` leaves no `failed` run row: the root and every descendant run that isn't `completed` end `cancelled`. Dry runs and their child runs are recorded with `dry_run = 1` and hidden from run lists (`conductor_list_runs`, `GET /api/workflows/runs`, the TUI); `include_dry_run` shows them. The agent runs that drive the root and every descendant run end `cancelled` with the smoke reason unless already `completed`, and are hidden from agent-run lists too (`conductor_list_agent_runs` takes `include_dry_run`), so a smoke fires no `agent_run.*` notification. That hiding rests on a `dry_run = 1` workflow run pointing at the driver, so a driver is briefly visible between its creation and its run row's insert. A smoke that fails before an agent or gate step still records its agent run as `failed`.

## Drawing a workflow

`conductor workflow diagram <name> [<repo>] [<worktree>]` prints the workflow as a Mermaid `flowchart TD`, which GitHub renders in a ```` ```mermaid ```` block (#4283). The graph and the renderer are runkon-flow's (`graph.rs`, `render.rs`).

- `<name>` resolves like `workflow run` and `workflow validate`: the worktree, the repo's `.conductor/workflows/`, then the pinned pipeline base. `--file <path>` draws a `.wf` file instead, and `--template-file <path>` the body of a `.wft` template.
- The workflow is validated first, and a step with an error is drawn in the `error` class (red); an error that names no drawn step goes in a note node at the top. `--no-validate` skips that. It exits 0 whenever it drew, errors included, and non-zero when the workflow doesn't resolve or parse, or `--focus` names no step.
- `--depth N` draws `call workflow` children N levels deep as their own subgraphs, resolved like the parent (so a child from the pipeline base expands); the default 0 draws each as one node. A child that can't load is drawn as one node marked `(not found)` or `(can't load)`, and a cycle is drawn once, dashed.
- `--collapse-do` draws each plain `do { … }` as one node. `--focus <step>` draws only that step or block and what it contains.
- `--format json` prints the graph (nodes, edges, subgraphs) instead of Mermaid.
- Shapes: an agent `call` is a rectangle, a `script` a subroutine box, a gate a hexagon, `if`, `unless` and the `while` test diamonds, `foreach` a stacked rectangle, `call workflow` a rounded rectangle and `stop` a double circle. Optional calls are dashed.
- The MCP tool `conductor_workflow_diagram` takes the same options and returns the text.
- A PR the pipeline opens gets a `## Workflow diagrams` section with the base's and the PR's diagram of each workflow and template it changes ([pipeline/README.md](../../pipeline/README.md#workflow-diagrams-in-the-pr-pr_body-workflow_diagrams)), unless the repo turns it off with `[pr_body] workflow_diagrams = false`.

## Checklist

For a change to a `.wf` file or template:

1. The word after `gate` is one of `human_approval`, `human_review`, `pr_checks`, `pr_approval`, `quality_gate`.
2. Every condition names a step that ran earlier in the same iteration, and the marker has a producer.
3. No `&&`, `||`, `!` or comparisons.
4. Every loop has `max_iterations` and an exit marker that can be emitted.
5. Step names are unique, or the repetition is a deliberate retry.
6. Structured data is read from `prior_output`, not `prior_context`.
7. Script steps print their own markers; no schema marker is assumed for them.
8. FLOW_OUTPUT is three lines, valid JSON, the last block printed.
9. Gates set `timeout` and `on_timeout`, or, on a human gate that should wait as long as it takes, `timeout = none` without `on_timeout`.
10. Side effects honour `DRY_RUN` and are safe to repeat on resume.
11. `conductor workflow validate --dry-run <name>` passes for each changed workflow.
