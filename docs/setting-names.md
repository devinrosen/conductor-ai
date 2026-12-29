# Naming a setting

The rules for the name of a new or renamed setting in `.conductor/pipeline.toml`,
`.conductor/verify.toml` and `~/.conductor/config.toml` (#4500). A setting's name is hard to change
once it ships: the old name has to keep working. So it is checked before the work starts and again
on the PR.

Names of commands, options, routes and workflow inputs are out of scope.

## The rules

### 1. The table, the key and the value read like a sentence together

- Good: `[queue.branch_suites] merges_between_runs = 5`: the branch suites run every 5 merges.
- Bad: `[queue.branch_suites] every_merges = 5`: every merges what?

### 2. An on/off setting says what is true when it is on

- Good: `runs_on_prs = true`: it runs on PRs.
- Bad: `pr_checks = true`: are there checks, do they pass, or are they skipped? (Its old name;
  every rename is in the [table of old setting names](../pipeline/README.md#old-setting-names).)

### 3. One word means one thing

- Good: `base = "0.27.0"` for a version, and `base_branch = "main"` for a branch.
- Bad: `base = "0.27.0"` (a version) in one table and `base = "main"` (a branch) in another.

### 4. Use the word conductor already has

- Good: `pool = "cargo"`: conductor calls it a pool.
- Bad: `resource = "cargo"`: a second word for the same thing.

### 5. A value's unit is never only in the docs

- In `pipeline.toml` and `verify.toml` a duration is a string with its unit.
  - Good: `timeout = "2m"`.
  - Bad: `timeout = 120`: seconds or minutes? And not `timeout_seconds = 120` either: there, a
    duration is a string.
- In `~/.conductor/config.toml`, whose durations have their unit in the name
  (`stall_floor_minutes`), a new one may do the same or be a string: `slow_request_ms` and
  `agent_minutes` are fine there, and so is `timeout = "2m"`.
  - Bad: `slow_request = 500`.
- Any other unit is in the name, in every file.
  - Good: `cost_cap_usd = 20`.
  - Bad: `cost_cap = 20`.

## Which rules are checked

Rules 2 to 5 can be checked:

- The ready check (`.conductor/ready-check.md`) holds a ticket whose new or renamed setting breaks
  one of them, and suggests a better name.
- The Setting Names reviewer (`.conductor/agents/review-setting-names.md`) reports one as a
  `warning`, with a suggested name.

Rule 1 is taste, so it never holds a ticket or blocks a PR: it is a line in the ready check's note
and a suggestion in the reviewer's summary.

Both look only at settings that a ticket or PR adds or renames. An existing name is renamed only by
a ticket of its own, never as a finding on an unrelated PR.
