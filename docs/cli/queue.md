# conductor queue

<!-- Generated from the clap definitions: don't edit. Run `cargo run --bin gen-cli-docs` instead. -->

```text
The machine-wide milestone queue: what to work on, in what order

Usage: conductor queue <COMMAND>

Commands:
  add               Queue a milestone's open tickets, or the tickets given, or with --release the release itself. Tickets go behind what is already queued, or with --before or --after as one block next to a queued ticket, or with --first ahead of every ticket not yet started. Give at most one of --before, --after, --first and --last. Tickets already queued, or with a merged PR into the base, are skipped, and so are umbrella issues (ones other issues name in a `Part k/M of #U` header); naming an umbrella explicitly is refused unless `--force`. Order matters only for items not yet started
  status            Show the queue items: state, run, PR, the dependencies a waiting item waits on, and the gate where a run or merge waits for a person. Finished (merged, closed and cancelled) items are hidden without `--all`. `--repo` and `--base` show only some items, and `--brief` one line per unfinished item. The device suites list only the current base branches, those with an unfinished item, a run of their suites going on or starting again later, or their merges held, unless `--all` or the plain `--json` asks for every base on record
  show              Show everything about one queue item, in this order and leaving out what doesn't apply: its state with the base branch, PR and cost; what it waits for (the ready check's questions in full, the gate's prompt, run ID and step ID and whether an agent may answer it, or the blockers); why it failed (each run from the item's run down to the failed step, and that step's error); the step at work in each run from the item's run down; its newest review's verdict, commit and blocking findings; and the commands that can come next. Read only: it reads the local database, doesn't ask GitHub (blockers are as the runner last stored them) and records nothing. The text cuts the error at 4,000 characters
  wait              Block until a queue item needs a person (a gate, a failure or a sign-off), an item costs more than --cost-cap, a step takes longer than usual (slow) or stopped making progress (stalled), an agent step shows a sign of being stuck, the runner holds new starts for the usage limit, nothing is left to run, the runner is gone, a release is ready to ship, or the wait times out. Reads the database, and writes only which slow and stalled steps, which stuck signs, which usage hold and which ready releases it has reported, and the wait itself: who started it, what it covers and ignores, and when it returned
  milestone-report  Show how long a milestone took and where the time went: how long its runs were going, working and waiting, the stretches with nothing running and why, each ticket's times, and the chain of tickets that set the end. Reads only the database
  recap             Show what happened since a time: the items that merged and what their runs cost, the items that need a person now, what agents did (gate answers, approvals, retries, fixing marks and rechecks, with their notes), the other events the database keeps, and the cost and run time of the window. Reads only the database
  remove            Remove tickets from the queue (refused while a run, gate, merge or ticket check is in flight), or with --release a queued release
  clear             Remove every pending, ready, failed or waiting item (or only one repo's). Items whose run, gate, merge or ticket check is in flight are kept and listed; finished items are kept. Without --yes, shows what would be removed and removes nothing
  move              Move one or several tickets, as a block in the order given, before or after another in the queue, first (ahead of every ticket not yet started) or last. Give exactly one of --before, --after, --first and --last. Order matters only for items not yet started: moving a running, gated, preparing or merging item changes nothing until it is retried, and the runner's ready check still runs before any start
  approve           Sign off on an item that `queue status` shows as `sign-off`: its PR's review was posted as a COMMENT, and the repo's verify-and-merge is too old to ask at its gate (pipeline base before 0.31.0). The queue runner then reruns it with the sign-off and merges the PR. A newer one asks at the `human_review` gate: answer that with `conductor workflow gate-approve`. On an item shown as `not-ready` (its check found the ticket not ready), it starts the item anyway, without checking it again. On a `pending` item that waits only for blockers that aren't synced tickets (their repo isn't registered, or they were never synced), it starts the item without them and prints them; a blocker added later holds it again
  retry             Retry a failed item: a failed ticket run resumes from the step `queue status` recommends, keeping its finished steps, or from --from-step; --start-over starts it over with a new run instead. A run that can't be resumed is refused with the reason, and nothing changes: start it over with --start-over. An item that failed in its merge (prepare-merge, merge-prepared or verify-and-merge) prepares and merges again. An item whose run found it already fixed is closed with --close-as-fixed, or started over. The items waiting behind it return to pending and become ready once it merges (at once when it is closed as fixed). `queue status` shows the recommended command for each item. With --after, the item waits for another queued ticket to merge first, and the runner then does the retry; a ticket run gets the new base in its worktree before it runs. On an item shown as `not-ready`, it checks the ticket again, as `queue recheck` does (`queue approve` starts it anyway). An item whose merge stopped at a human_review gate a person rejected with a note is fixed from that note with --fix-from-note. An item parked in its ticket run whose own run completed after the park, with its PR open, is taken on from that run's result (--use-finished-run, the default then): with an approved or accepted review it goes on to preparing the merge, and no new run starts
  recheck           Check a ticket that hasn't started again, whatever its ready check said: passed, not ready, failed to run or overridden. The check is due at once and the ticket doesn't start before it ends; it keeps its place in the queue and its blockers. If the check finds it not ready, it is held. Use it after editing a ticket that passed: an edit alone only checks a ticket shown as `not-ready` again. Refused for a ticket that started or finished, that was added with --no-check or whose check was skipped, and in a repo with `queue_check = false`. Changes nothing, and says so, when the check is already due or running
  answer            Answer a ticket its ready check held as not ready, in one command: post the text as a comment on its GitHub issue with the `gh` account in use, sync the issue (its comments are read live, its "blocked by" links and the state of each blocker are stored, and each blocker that is a synced ticket is read again), then check it again as `queue recheck` does. Refused, posting nothing, for a ticket that isn't held as not ready, one that isn't a GitHub issue, an empty text, a text that names a private registered repo (as `github check-text` finds it) and whatever `queue recheck` refuses; an agent needs `answer_holds`. If the sync or the check fails after the post, the comment stays: the error says it was posted and which command to run next, so don't post it again
  branch-suites     The device suites on a base branch (`[queue.branch_suites]` in the repo's `.conductor/pipeline.toml`): the setting, the merges counted since the last good commit, the run going on, the last run and its result, and the hold of the queue's merges after two failures. With --run, run the suites again on the base's newest commit: a pass lifts the hold. With --accept, lift the hold without a pass, for example to let the fix's PR merge; the suites run again at the next run: after the next merge, or at the release with `runs_only_at_release = true`. --accept is a person's decision: an agent is refused in every watch mode
  fixing            Mark a failed item as being fixed, with a note, so it stops needing a person: it shows as waiting, the runner doesn't start it and the items behind it keep waiting. A retry, --clear or the time limit ends the mark; after the time limit the item needs a person again. Running it again replaces the note and restarts the clock
  watch-mode        Show or set the watch mode: what an agent may do with queue items on this machine (#3999). Without a mode it shows the one in force, until when, what it allows and the modes there are. With one it sets it, for --for when given, else until it is changed; when the time is up the mode is `off` again. `off` (the default) lets an agent do nothing, `day` lets it answer holds (`queue recheck`) and retry, and `night` also lets it answer plan, review_stop, pipeline and removed_tests gates and set one `queue fixing` mark of an hour; `day` and `night` cap an item's cost at $20. `[queue.watch_modes.<name>]` in config.toml changes them or adds others. A repo's `[queue.agent]` in .conductor/pipeline.toml sets the most any mode allows there; without it an agent may do nothing in that repo. Only a person sets the mode: the call is refused (exit 74) in an agent's shell (CLAUDECODE=1), also with --actor person
  hold              Hold an item's merge until another queued ticket merges (or is closed as fixed). The item keeps its state, its ticket run goes on and its PR is still prepared; only its merge waits, and the prepared items behind it may merge first. If the other ticket fails, needs a person or leaves the queue, the hold ends and the item is parked as a failed merge with the reason once it is approved or prepared (`queue retry` then runs the merge again). For a pending, ready, running, gated, approved, preparing or prepared item; to have a failed item wait, use `queue retry --after`. Running it again replaces the hold
  run               Start the queue runner: one process per machine that starts ready items (up to `[queue] max_concurrent` at a time), watches their runs, prepares approved PRs side by side with prepare-merge, merges prepared PRs one at a time per repo and base with merge-prepared (verify-and-merge in a repo without it) and moves each item along. It also resumes workflow runs whose process died, queued or not. Reports the runner already running, cancels its pending stop and clears a usage hold, so the next launch is checked again
  stop              Ask the queue runner to stop starting items and exit. Runs already started keep going, but a stopped runner records none of them ending and merges nothing. The runner exits with 0 and stays down until `queue run` or, with its launchd agent installed, the next login. To hold the queue and keep the runner up, or to hold it across a reboot, use `queue pause`
  pause             Pause the queue: the runner keeps running, records the runs that end, resumes runs after a usage limit or a dead engine and keeps its claim, but starts no ticket run and no ticket check. Runs in flight keep going, unless --in-flight pauses them too. Stored, so it outlasts `queue stop` + `queue run` and a reboot, and holds with no runner running: the way to keep the queue held across a reboot. Pausing a paused queue replaces the pause
  resume            End the queue pause: first resume the runs `queue pause --in-flight` paused, then the runner's next poll starts the next item
  pool              See the queue's pools, with who holds and who waits for a place, and change how many places one has, and which workflows use it, while the runner goes on
  service           Run the queue runner as a launchd user agent, which starts it at every login (macOS)
  help              Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help
```

## conductor queue add

```text
Queue a milestone's open tickets, or the tickets given, or with --release the release itself. Tickets go behind what is already queued, or with --before or --after as one block next to a queued ticket, or with --first ahead of every ticket not yet started. Give at most one of --before, --after, --first and --last. Tickets already queued, or with a merged PR into the base, are skipped, and so are umbrella issues (ones other issues name in a `Part k/M of #U` header); naming an umbrella explicitly is refused unless `--force`. Order matters only for items not yet started

Usage: conductor queue add [OPTIONS] <REPO> [TICKETS]...

Arguments:
  <REPO>
          Repo slug

  [TICKETS]...
          Tickets to queue (source id, `#n` or ULID), in order. A ticket conductor doesn't know yet syncs the repo's tickets first, once for all of them; one still unknown after the sync is refused, adding nothing

Options:
      --milestone <MILESTONE>
          Queue this GitHub milestone's open issues, in issue order

      --base <BASE>
          Branch the PRs target [default: with --milestone, the milestone's release branch (release/<milestone>), refused when it doesn't exist unless --after-release is given; otherwise the repo's default branch]. A branch other than the default one that origin doesn't have is refused, adding nothing, unless --after-release is given

      --workflow <WORKFLOW>
          Workflow to run for each item [default: ticket-to-pr]

      --force
          Queue an explicitly named umbrella issue (one other issues name in a `Part k/M of #U` header)

      --force-base
          With --milestone, allow --base <the repo's default branch> when the milestone's release branch exists

      --no-check
          Don't check that the tickets are ready before they start. By default the runner checks each new ticket with qualify-ticket-comment first and holds one that isn't ready; `[repos.<slug>] queue_check = false` turns it off for a repo

      --before <TICKET>
          Put the new tickets, in order, directly before this queued ticket instead of at the end; refused, adding nothing, when it isn't queued, or, with --after-release, when it isn't of the same repo and base as the new tickets

      --after <TICKET>
          Put the new tickets, in order, directly after this queued ticket instead of at the end; refused, adding nothing, when it isn't queued, or, with --after-release, when it isn't of the same repo and base as the new tickets

      --first
          Put the new tickets, in order, ahead of every ticket not yet started (pending or ready); started items keep their places. They still get their ready check and still wait on their blockers

      --last
          Put the new tickets behind every item (the default; makes it explicit)

      --after-release <VERSION>
          Wait for release VERSION to ship before the tickets start: its PR into the default branch has merged and tag v<VERSION> is on that branch. The base (release/<milestone> with --milestone, or --base release/<version>) may not exist yet: the runner creates it from the default branch once the release ships, and the tickets start from it. Until then they are pending, and `queue status` names the release. With --before or --after, the tickets go at that place; that ticket must be of the same repo and base

      --release <VERSION>
          Queue release VERSION itself instead of tickets: once its milestone has no open issue and every queued item for release/<VERSION> merged or was closed, the runner starts the `release` workflow in the worktree chore-release-<VERSION>, cut from the release branch, as a run outside the queue. An existing worktree is used when it is clean and has no commits of its own (fast-forwarded when behind); otherwise the release fails and nothing in it is touched. Its gate is a person's. `queue status` shows it on its `Release` line. Takes no tickets and none of --milestone, --base, --after-release, --workflow, --before, --after, --first, --last, --force, --force-base or --no-check. Refused, adding nothing (exit 27): a version without a branch on origin and without a queued item, one that shipped, one queued already, and a repo without a `release` workflow

  -h, --help
          Print help
```

## conductor queue status

```text
Show the queue items: state, run, PR, the dependencies a waiting item waits on, and the gate where a run or merge waits for a person. Finished (merged, closed and cancelled) items are hidden without `--all`. `--repo` and `--base` show only some items, and `--brief` one line per unfinished item. The device suites list only the current base branches, those with an unfinished item, a run of their suites going on or starting again later, or their merges held, unless `--all` or the plain `--json` asks for every base on record

Usage: conductor queue status [OPTIONS]

Options:
      --json
          Output JSON, never with color: every item, unless `--repo`, `--base`, `--open` or `--brief` leaves some out. An item with a request has `agent_handling`: whether an agent is handling it, why, and until when; and one whose request is a gate, a sign-off, a held check or a failure has `agent_may`: whether an agent may answer it now, and why not. The `runner` object and `watch_mode` are in every form. `branch_suites` has every base on record, and only the current ones with `--open` or `--brief` (left out when there is none)

      --all
          Show finished (merged, closed and cancelled) items too, and every base on record in the device suites; `--json` has them unless `--open` or `--brief` is given

      --repo <SLUG>
          Only the items of this repo; repeat for more repos. `in_flight` and the branch suites follow it. An unknown repo is an error [default: every repo]

      --base <BRANCH>
          Only the items with this base branch, such as `release/1.2.0`. A base with no items gives an empty list

      --open
          With `--json`, leave out the finished (merged, closed, handed_off and cancelled) items, and the bases that aren't current; the text form already does

      --brief
          One line per unfinished item: place, ticket, state, the current step and its time, and the reason or question cut to 120 characters. With `--json`, the runner, `watch_mode`, `in_flight` and per item `ticket`, `state`, `base_branch`, `pr`, `run_id`, `step`, `step_secs`, `needs_person`, `reason` and `cost_usd`. Only the current bases in the device suites

      --color <WHEN>
          When to color the state. `auto` colors only a terminal and honors `NO_COLOR`; `always` and `never` override both

          Possible values:
          - auto:   Only on a terminal, and not when `NO_COLOR` is set
          - always: Even when piped or with `NO_COLOR` set
          - never:  No color

          [default: auto]

      --server <NAME>
          Ask another conductor server instead: a name from `conductor server remote list`. The output has the same form, without the device suites and what agents may do; where it came from goes to stderr. `--repo` is matched by name and needn't be registered here. That server sends only unfinished items, so `--all` is refused. Exits 36 when it doesn't answer, 37 when it refuses the key, and 27 for an unknown name

  -h, --help
          Print help (see a summary with '-h')
```

## conductor queue show

```text
Show everything about one queue item, in this order and leaving out what doesn't apply: its state with the base branch, PR and cost; what it waits for (the ready check's questions in full, the gate's prompt, run ID and step ID and whether an agent may answer it, or the blockers); why it failed (each run from the item's run down to the failed step, and that step's error); the step at work in each run from the item's run down; its newest review's verdict, commit and blocking findings; and the commands that can come next. Read only: it reads the local database, doesn't ask GitHub (blockers are as the runner last stored them) and records nothing. The text cuts the error at 4,000 characters

Usage: conductor queue show [OPTIONS] <TICKET>

Arguments:
  <TICKET>
          The ticket: `<repo>#<n>`, a bare number, a ticket ULID or a queue item id

Options:
      --json
          Output JSON, with nothing cut: `shown_state`, `item` (the item as `queue status --json` has it), `waits`, `failure`, `running`, `review` and `next`. The same as the MCP tool `conductor_queue_show`

  -h, --help
          Print help
```

## conductor queue wait

```text
Block until a queue item needs a person (a gate, a failure or a sign-off), an item costs more than --cost-cap, a step takes longer than usual (slow) or stopped making progress (stalled), an agent step shows a sign of being stuck, the runner holds new starts for the usage limit, nothing is left to run, the runner is gone, a release is ready to ship, or the wait times out. Reads the database, and writes only which slow and stalled steps, which stuck signs, which usage hold and which ready releases it has reported, and the wait itself: who started it, what it covers and ignores, and when it returned

Usage: conductor queue wait [OPTIONS]

Options:
      --repo <SLUG>
          Count only this repo's items (repeat for more repos) [default: every repo]

      --timeout <SECS>
          Give up after this many seconds [default: no limit]

      --exit-on <EVENTS>
          End the wait only on these events, comma-separated: gate, parked, stalled, slow, done, runner-gone, over-cost, usage-hold, disk-hold, branch-suites-failed, stuck, release-ready, script-wait [default: all of them]. A timeout always ends the wait. Leaving out slow, stalled, stuck, usage-hold, disk-hold or release-ready doesn't use up that report; leaving out done with no --timeout can wait forever once the queue is empty

      --cost-cap <USD>
          Return over_cost (8) when a running, gated, preparing or merging item's runs, with their child runs, have recorded more than this many US dollars: the sum `workflow run-stats` reports. It only reports [default: no cap]

      --ignore <TICKET>
          Don't end the wait for what this ticket needs a person for now: its open gate, its failure or sign-off, its ready-check hold, or the wait of a script of its run (repeat for more tickets). `<repo>#<n>`, a bare number, a ticket ULID or a queue item id. Anything else it needs a person for later ends the wait

      --since <CURSOR>
          Don't end the wait for what an earlier result reported while it stays the same: pass that result's `cursor` from the JSON. A cursor that can't be read is an error: start without --since

      --json
          Print the result as JSON

  -h, --help
          Print help

Exit codes:
  0  nothing left to run
  2  timeout
  3  stalled: a step is past its usual time and makes no progress (an agent, or a script whose reported progress stands still)
  4  an item's run or merge waits at a gate for a person
  5  an item failed or needs a sign-off (items that only wait behind it don't count)
  6  items are left to run, but the queue runner is not running
  7  slow: a step takes longer than usual for its repo
  8  over_cost: with --cost-cap, a running, gated, preparing or merging item has cost more than the cap
  9  usage_hold: the runner holds new starts until the usage window resets; nothing needs doing
  10 disk_hold: the runner starts nothing new until there is free disk space (`[queue] min_free_disk_gb`); runs in flight go on, and nothing needs doing if space frees itself
  11 branch_suites_failed: the device suites of `[queue.branch_suites]` failed twice on a base branch, so the queue merges nothing more into it; `conductor queue branch-suites <repo> --base <branch>` runs them again (`--run`) or accepts the failure (`--accept`)
  12 stuck: an agent step shows a sign of being stuck, such as no change to its worktree in `[agents] stuck_no_change_turns` turns; it only warns, and the agent goes on
  13 release_ready: every issue of a release the queue watches is closed and the release hasn't shipped, by the runner's record of it (`releases` in the JSON, with the tickets that wait for it); a person starts the release
  14 script_waiting: a running script step waits for a person, such as for a dialog on the machine; the output gives its message. The step keeps running and nothing in conductor answers it: tell the owner

A gate goes before a failed item when there are both, and both go before a script that waits for a person; the output lists them all. They go before an item over the cost cap, which goes before a stalled or slow step, which goes before a stuck sign, which goes before a usage hold, which goes before a held base branch, which goes before a disk space hold. A release ready to ship goes after everything else, nothing left to run too: with nothing left to run the wait still returns 0, and every result lists the ready releases of its repos in `releases`. A ready release is reported once per release and set of issues, whoever waits: an issue added and closed later reports it again. A held base branch makes every wait return, as a failed item does, until a person lifts the hold. So does a script that waits for a person, until it clears the wait or its step ends; a new message is a new wait. An item over the cap is only reported, never stopped, and it makes the next wait return at once too, as a failed item does, until it is retried, removed or the cap is raised. A usage hold is reported once per reset time, whoever waits: a later hold with the same reset time doesn't end the wait. A disk space hold is reported once per hold, whoever waits. Each slow step is reported once, and a stalled one again every `[queue] stall_repeat_minutes` (default 30) or after it made progress, whoever waits; the runs go on. Each stuck sign is reported once, whoever waits. An item left failed or unsigned makes the next wait return at once: retry, approve or remove it first, or pass `--ignore`. In the JSON both are `parked`. An item marked with `queue fixing` doesn't end the wait while its mark lasts (it counts as left to run, so the wait doesn't return 0 either); once the mark runs out it ends the wait as parked (5). A ticket edited while its ready check ran (`settling` in `queue status`) doesn't end the wait either: the runner checks it again once its edits settle, and only a re-check that holds it as not ready ends the wait (5). `--exit-on` leaves out the events no one needs to act on, e.g. `--exit-on gate,parked,stalled,done` waits through a slow step. `--ignore <ticket>` is for an item that waits for its owner while others go on: its present gate, failure or hold doesn't end the wait and doesn't count as left to run, but another gate, or a failure after it ran again, does end it, and so does a slow or stalled step. Every outcome lists the ignored items that still wait (`ignored` in the JSON), and names the ones that needed nobody when the wait started (`nothing_to_ignore`), such as a known ticket with no queue item any more (removed, or merged outside the queue). Every result has a `cursor` in the JSON: `--since <cursor>` on the next wait doesn't end it for what that result reported while it stays the same (the same gate, failure, ready-check hold, item over the cap or held base branch), but anything that changed since does, at once. Those items are listed after the new ones (`seen` in the JSON) and don't count as left to run, and unlike `--ignore` they stay in the waiting agent's hands. A wait an agent started (the MCP tool, or the CLI under `CLAUDECODE=1`) watches the queue for the notices: a request it covers that the watch mode and the repo's `[queue.agent]` let an agent act on is in an agent's hands while the wait runs and for `[queue] agent_minutes` (default 15) after it returned, but no longer than that from when the request began to wait unless a `queue fixing` mark lasts. Then its owner is told (`needs_you.waiting`), and at once for a ticket given to `--ignore`. A wait a person started never counts. Any other exit code is an error, such as an unknown repo, or a ticket to ignore that conductor doesn't know, a bare number that matches no queue item or a ticket outside `--repo`, or a cursor that can't be read.

Example:
  conductor queue wait --repo my-repo --timeout 3600 --json
```

## conductor queue milestone-report

```text
Show how long a milestone took and where the time went: how long its runs were going, working and waiting, the stretches with nothing running and why, each ticket's times, and the chain of tickets that set the end. Reads only the database

Usage: conductor queue milestone-report [OPTIONS] --milestone <X.Y.Z>

Options:
      --milestone <X.Y.Z>
          The milestone, such as 1.2.0: the tickets whose base is release/<milestone>

      --repo <SLUG>
          Repo slug [default: the repo of the current directory]

      --json
          Print the report as JSON (its fields are below)

  -h, --help
          Print help

JSON (--json), with every length in milliseconds and null for an absent value:
  milestone, repo
  wall_ms              first ticket queued to last merge, or to now while none is merged
  running_ms           time with any run going; runs that overlap count once
  waits_ms             waits by kind, which can overlap: gate (a person), pool, external (CI),
                       usage (a usage limit), stopped (a failed run until its resume)
  pool_waits_recorded  all, some or none; waits_ms.pool is null unless all
  pool_waits           by pool, the longest waited_ms first: pool, waited_ms, longest_ms;
                       each ticket's own waits added up, so more than waits_ms.pool when
                       tickets wait side by side; [] when none waited; null unless all
  active_ms            running_ms less the time in which the runs only waited
  idle                 stretches with nothing running: from, to, label, item (the ticket)
  tickets              ticket, queued_at, started_at, merged_at, working_ms, pool_waits
                       (its own runs' waits by pool; null unless recorded for all of them)
  chain                the tickets that set the end, first to last
```

## conductor queue recap

```text
Show what happened since a time: the items that merged and what their runs cost, the items that need a person now, what agents did (gate answers, approvals, retries, fixing marks and rechecks, with their notes), the other events the database keeps, and the cost and run time of the window. Reads only the database

Usage: conductor queue recap [OPTIONS]

Options:
      --since <DURATION|TIME>
          The start of the window: a duration back in m, h or d (8h), or an RFC 3339 time [default: 12h]

      --repo <SLUG>
          Only this repo's items and actions [default: every repo]

      --json
          Print the recap as JSON (its fields are below)

  -h, --help
          Print help

JSON (--json), with times in RFC 3339, costs in US dollars, lengths in milliseconds and null for an absent value:
  since, until, repo   the window, and the repo with --repo (null for every repo)
  merged               item_id, repo, ticket, title, pr_number, merged_at, ticket_run_cost_usd,
                       prepare_run_cost_usd, merge_run_cost_usd, cost_usd (with child runs)
  waiting              items that need a person now: item_id, repo, ticket, title, kind (gate,
                       failed, sign_off, already_fixed, not_ready), reason, detail, since
  agent_actions        at, kind (gate_approve, gate_reject, approve, retry, fixing, fixing_clear,
                       recheck), actor, repo, ticket, item_id, run_id, step_name, detail, note
  not_recorded         gate answers from before conductor recorded who answered, as agent_actions
                       with actor not_recorded
  events               at, kind (added, runner_started, usage_hold, failure_fixed), repo, ticket,
                       detail
  totals               cost_usd, run_ms, merged
```

## conductor queue remove

```text
Remove tickets from the queue (refused while a run, gate, merge or ticket check is in flight), or with --release a queued release

Usage: conductor queue remove [OPTIONS] <TICKETS>...

Arguments:
  <TICKETS>...
          Tickets: `<repo>#<n>`, a bare number, a ticket ULID or a queue item id. With --release, the repo's slug alone

Options:
      --release <VERSION>
          Unqueue the queued release VERSION of the repo given (`conductor queue remove <repo> --release <VERSION>`). A run it started goes on. With tickets it is refused (exit 2); a release that isn't queued is refused with exit 27

  -h, --help
          Print help
```

## conductor queue clear

```text
Remove every pending, ready, failed or waiting item (or only one repo's). Items whose run, gate, merge or ticket check is in flight are kept and listed; finished items are kept. Without --yes, shows what would be removed and removes nothing

Usage: conductor queue clear [OPTIONS]

Options:
      --repo <SLUG>
          Clear only this repo's items [default: every repo]

      --yes
          Remove the items (without it, only show what would be removed)

      --json
          Print the report as JSON

  -h, --help
          Print help
```

## conductor queue move

```text
Move one or several tickets, as a block in the order given, before or after another in the queue, first (ahead of every ticket not yet started) or last. Give exactly one of --before, --after, --first and --last. Order matters only for items not yet started: moving a running, gated, preparing or merging item changes nothing until it is retried, and the runner's ready check still runs before any start

Usage: conductor queue move <--before <BEFORE>|--after <AFTER>|--first|--last> <TICKETS>...

Arguments:
  <TICKETS>...
          The tickets to move, as a block in the order given

Options:
      --before <BEFORE>
          Place them directly before this ticket

      --after <AFTER>
          Place them directly after this ticket

      --first
          Place them ahead of every ticket not yet started (pending or ready); running, gated, approved, preparing, prepared and merging items keep their places

      --last
          Place them behind every item

  -h, --help
          Print help
```

## conductor queue approve

```text
Sign off on an item that `queue status` shows as `sign-off`: its PR's review was posted as a COMMENT, and the repo's verify-and-merge is too old to ask at its gate (pipeline base before 0.31.0). The queue runner then reruns it with the sign-off and merges the PR. A newer one asks at the `human_review` gate: answer that with `conductor workflow gate-approve`. On an item shown as `not-ready` (its check found the ticket not ready), it starts the item anyway, without checking it again. On a `pending` item that waits only for blockers that aren't synced tickets (their repo isn't registered, or they were never synced), it starts the item without them and prints them; a blocker added later holds it again

Usage: conductor queue approve [OPTIONS] <TICKET>

Arguments:
  <TICKET>
          The ticket: `<repo>#<n>`, a bare number, a ticket ULID or a queue item id

Options:
      --actor <ACTOR>
          Record the action as a person's or an agent's [default: agent when CLAUDECODE=1, which Claude Code sets in its shells, else person]

  -h, --help
          Print help
```

## conductor queue retry

```text
Retry a failed item: a failed ticket run resumes from the step `queue status` recommends, keeping its finished steps, or from --from-step; --start-over starts it over with a new run instead. A run that can't be resumed is refused with the reason, and nothing changes: start it over with --start-over. An item that failed in its merge (prepare-merge, merge-prepared or verify-and-merge) prepares and merges again. An item whose run found it already fixed is closed with --close-as-fixed, or started over. The items waiting behind it return to pending and become ready once it merges (at once when it is closed as fixed). `queue status` shows the recommended command for each item. With --after, the item waits for another queued ticket to merge first, and the runner then does the retry; a ticket run gets the new base in its worktree before it runs. On an item shown as `not-ready`, it checks the ticket again, as `queue recheck` does (`queue approve` starts it anyway). An item whose merge stopped at a human_review gate a person rejected with a note is fixed from that note with --fix-from-note. An item parked in its ticket run whose own run completed after the park, with its PR open, is taken on from that run's result (--use-finished-run, the default then): with an approved or accepted review it goes on to preparing the merge, and no new run starts

Usage: conductor queue retry [OPTIONS] <TICKET>

Arguments:
  <TICKET>
          The ticket: `<repo>#<n>`, a bare number, a ticket ULID or a queue item id

Options:
      --from-step <STEP>
          Resume the failed run from this step instead of the recommended one (not for an item that failed in its merge)

      --close-as-fixed
          For an item whose run found it already fixed: close its GitHub issue as completed, with a link to the evidence, and finish the item

      --start-over
          Start the ticket over with a new run, instead of resuming its run (a retry without options starts over only an item whose run found it already fixed)

      --fix-from-note
          For an item whose merge stopped at the human_review gate a person rejected with a note: have an agent make the change the note asks for (one fix round: build, test, push and review), then run the merge again and ask at the gate again if needed

      --use-finished-run
          For an item parked in its ticket run whose own run completed after the park, with its PR open: take it on from that run's result. With an approved or accepted review it goes on to preparing the merge; with any other it is parked again. Starts no new run. The default for such an item

      --after <TICKET>
          Wait for this queued ticket to merge (or be closed as fixed) first: the item is pending until then, and needs a person again if that ticket fails or leaves the queue. Refused when that ticket already merged: retry without it

      --max-turns <N>
          Give the agent step --from-step names a limit of N turns, for each of its attempts in the resumed run, instead of its `max_turns` in the .wf file and `[agents] max_turns`. Later steps keep their own limit, and a retry without it has the usual limits again. For an item whose run stopped at an agent's turn limit twice in a row; its reason in `queue status` gives the command. An agent may make such a retry once for an item, when the worktree changed between the two stops and the item is under its cost cap

      --actor <ACTOR>
          Record the action as a person's or an agent's [default: agent when CLAUDECODE=1, which Claude Code sets in its shells, else person]

  -h, --help
          Print help
```

## conductor queue recheck

```text
Check a ticket that hasn't started again, whatever its ready check said: passed, not ready, failed to run or overridden. The check is due at once and the ticket doesn't start before it ends; it keeps its place in the queue and its blockers. If the check finds it not ready, it is held. Use it after editing a ticket that passed: an edit alone only checks a ticket shown as `not-ready` again. Refused for a ticket that started or finished, that was added with --no-check or whose check was skipped, and in a repo with `queue_check = false`. Changes nothing, and says so, when the check is already due or running

Usage: conductor queue recheck [OPTIONS] <TICKET>

Arguments:
  <TICKET>
          The ticket: `<repo>#<n>`, a bare number, a ticket ULID or a queue item id

Options:
      --actor <ACTOR>
          Record the action as a person's or an agent's [default: agent when CLAUDECODE=1, which Claude Code sets in its shells, else person]

  -h, --help
          Print help
```

## conductor queue answer

```text
Answer a ticket its ready check held as not ready, in one command: post the text as a comment on its GitHub issue with the `gh` account in use, sync the issue (its comments are read live, its "blocked by" links and the state of each blocker are stored, and each blocker that is a synced ticket is read again), then check it again as `queue recheck` does. Refused, posting nothing, for a ticket that isn't held as not ready, one that isn't a GitHub issue, an empty text, a text that names a private registered repo (as `github check-text` finds it) and whatever `queue recheck` refuses; an agent needs `answer_holds`. If the sync or the check fails after the post, the comment stays: the error says it was posted and which command to run next, so don't post it again

Usage: conductor queue answer [OPTIONS] <--body <BODY>|--body-file <PATH>> <TICKET>

Arguments:
  <TICKET>
          The ticket: `<repo>#<n>`, a bare number, a ticket ULID or a queue item id

Options:
      --body <BODY>
          The answer to post

      --body-file <PATH>
          Read the answer from this file (`-` reads stdin)

      --actor <ACTOR>
          Record the action as a person's or an agent's [default: agent when CLAUDECODE=1, which Claude Code sets in its shells, else person]

  -h, --help
          Print help
```

## conductor queue branch-suites

```text
The device suites on a base branch (`[queue.branch_suites]` in the repo's `.conductor/pipeline.toml`): the setting, the merges counted since the last good commit, the run going on, the last run and its result, and the hold of the queue's merges after two failures. With --run, run the suites again on the base's newest commit: a pass lifts the hold. With --accept, lift the hold without a pass, for example to let the fix's PR merge; the suites run again at the next run: after the next merge, or at the release with `runs_only_at_release = true`. --accept is a person's decision: an agent is refused in every watch mode

Usage: conductor queue branch-suites [OPTIONS] --base <BRANCH> <REPO>

Arguments:
  <REPO>
          The repo's slug

Options:
      --base <BRANCH>
          The base branch, such as `release/2.9`

      --run
          Run the suites again on the base's newest commit; refused while a run goes on

      --accept
          Lift the hold without a pass: the newest commit becomes the last good one

      --json
          Print the state as JSON

      --actor <ACTOR>
          Record the action as a person's or an agent's [default: agent when CLAUDECODE=1, which Claude Code sets in its shells, else person]

  -h, --help
          Print help
```

## conductor queue fixing

```text
Mark a failed item as being fixed, with a note, so it stops needing a person: it shows as waiting, the runner doesn't start it and the items behind it keep waiting. A retry, --clear or the time limit ends the mark; after the time limit the item needs a person again. Running it again replaces the note and restarts the clock

Usage: conductor queue fixing [OPTIONS] <TICKET>

Arguments:
  <TICKET>
          The ticket: `<repo>#<n>`, a bare number, a ticket ULID or a queue item id

Options:
      --note <NOTE>
          What is being done about it (at most 200 characters)

      --for <HOURS>
          How many hours the mark lasts, 1 to 24 [default: 4]

      --clear
          Remove the mark: the item is failed again and needs a person

      --actor <ACTOR>
          Record the action as a person's or an agent's [default: agent when CLAUDECODE=1, which Claude Code sets in its shells, else person]

  -h, --help
          Print help
```

## conductor queue watch-mode

```text
Show or set the watch mode: what an agent may do with queue items on this machine (#3999). Without a mode it shows the one in force, until when, what it allows and the modes there are. With one it sets it, for --for when given, else until it is changed; when the time is up the mode is `off` again. `off` (the default) lets an agent do nothing, `day` lets it answer holds (`queue recheck`) and retry, and `night` also lets it answer plan, review_stop, pipeline and removed_tests gates and set one `queue fixing` mark of an hour; `day` and `night` cap an item's cost at $20. `[queue.watch_modes.<name>]` in config.toml changes them or adds others. A repo's `[queue.agent]` in .conductor/pipeline.toml sets the most any mode allows there; without it an agent may do nothing in that repo. Only a person sets the mode: the call is refused (exit 74) in an agent's shell (CLAUDECODE=1), also with --actor person

Usage: conductor queue watch-mode [OPTIONS] [MODE]

Arguments:
  [MODE]
          The mode to set: off, day, night or one of config.toml's

Options:
      --for <DURATION>
          How long it lasts: 10h, 90m, 2d. Without it, until it is changed

      --json
          Print the mode in force as JSON: mode, until, limits

      --actor <ACTOR>
          Record the action as a person's or an agent's [default: agent when CLAUDECODE=1, which Claude Code sets in its shells, else person]

  -h, --help
          Print help
```

## conductor queue hold

```text
Hold an item's merge until another queued ticket merges (or is closed as fixed). The item keeps its state, its ticket run goes on and its PR is still prepared; only its merge waits, and the prepared items behind it may merge first. If the other ticket fails, needs a person or leaves the queue, the hold ends and the item is parked as a failed merge with the reason once it is approved or prepared (`queue retry` then runs the merge again). For a pending, ready, running, gated, approved, preparing or prepared item; to have a failed item wait, use `queue retry --after`. Running it again replaces the hold

Usage: conductor queue hold [OPTIONS] <TICKET>

Arguments:
  <TICKET>
          The ticket: `<repo>#<n>`, a bare number, a ticket ULID or a queue item id

Options:
      --after <TICKET>
          The queued ticket whose merge the item's merge waits for

      --clear
          End the hold: the item merges at its turn

  -h, --help
          Print help
```

## conductor queue run

```text
Start the queue runner: one process per machine that starts ready items (up to `[queue] max_concurrent` at a time), watches their runs, prepares approved PRs side by side with prepare-merge, merges prepared PRs one at a time per repo and base with merge-prepared (verify-and-merge in a repo without it) and moves each item along. It also resumes workflow runs whose process died, queued or not. Reports the runner already running, cancels its pending stop and clears a usage hold, so the next launch is checked again

With the runner's launchd agent installed (`conductor queue service install`, macOS), the agent starts it, on the installed conductor. Without it, the runner is a detached process.

Before each poll the runner looks whether its database file is still the one it opened. When the file is deleted, or another file replaced it, at two looks in a row, it polls no more, logs why and exits with code 77. Start it again with `conductor queue run`.

Usage: conductor queue run [OPTIONS]

Options:
      --foreground
          Run the loop in this process instead of starting a detached one

  -h, --help
          Print help (see a summary with '-h')
```

## conductor queue stop

```text
Ask the queue runner to stop starting items and exit. Runs already started keep going, but a stopped runner records none of them ending and merges nothing. The runner exits with 0 and stays down until `queue run` or, with its launchd agent installed, the next login. To hold the queue and keep the runner up, or to hold it across a reboot, use `queue pause`

Usage: conductor queue stop

Options:
  -h, --help
          Print help
```

## conductor queue pause

```text
Pause the queue: the runner keeps running, records the runs that end, resumes runs after a usage limit or a dead engine and keeps its claim, but starts no ticket run and no ticket check. Runs in flight keep going, unless --in-flight pauses them too. Stored, so it outlasts `queue stop` + `queue run` and a reboot, and holds with no runner running: the way to keep the queue held across a reboot. Pausing a paused queue replaces the pause

Usage: conductor queue pause [OPTIONS]

Options:
      --reason <REASON>
          Why the queue is paused (at most 200 characters), shown by `queue status`

      --for <DURATION>
          End the pause by itself after this long: 30m, 2h, 1d (at most 30 days). Without it the pause lasts until `queue resume`

      --let-merges-finish
          Still merge approved items while paused, so the queue drains. Without it they wait too

      --in-flight
          Also pause the runs of the items under way at their next step. `queue resume` resumes the runs this paused, and no others

      --except <TICKET>...
          Leave these tickets out (`N` or `repo#N`): they start, go on and merge as usual

  -h, --help
          Print help

--in-flight pauses the run of each item under way (ticket runs, preparations and merges) at its next step: the step that runs finishes first. A run someone had paused before is left as it is. `conductor queue resume` resumes the runs this pause paused, before anything new starts, and no others.

--except leaves the named tickets out: they start, go on and merge as usual, and go first in a pool's line. Runs of other items already under way go on unless --in-flight is given.

Examples:
  conductor queue pause --in-flight --reason "installing 1.2.0"
  conductor queue pause --except 4351 --in-flight
  conductor queue pause --except alpha#12 alpha#13 --let-merges-finish
```

## conductor queue resume

```text
End the queue pause: first resume the runs `queue pause --in-flight` paused, then the runner's next poll starts the next item

Usage: conductor queue resume

Options:
  -h, --help
          Print help
```

## conductor queue pool

```text
See the queue's pools, with who holds and who waits for a place, and change how many places one has, and which workflows use it, while the runner goes on

Usage: conductor queue pool <COMMAND>

Commands:
  list      Show every pool: its size and where that comes from, and who has or waits for a place, each with its ticket or workflow, and which workflows use it: set live, by the config or built in. Needs no running queue runner
  set       Give a pool another number of places, from the runner's next poll on. The size outlasts `queue stop` + `queue run` and wins over the config until `queue pool reset` or the end of `--for`. Lowering it stops nothing: whoever has a place keeps it until it is done. More `agent` places use up the Claude usage window faster, so that one also prints the latest usage reading
  reset     Give a pool its size from the config back, as the queue runner last recorded it when it started
  assign    Choose the pool in which a workflow's runs take their places, for the runs that start from now on. It outlasts `queue stop` + `queue run` and wins over the config until `queue pool unassign` or the end of `--for`. A run keeps the pool it started with. Of several assignments the most specific wins: a workflow in one repo, a workflow, `*` in one repo, `*`. Prints those that still win over the new one, with the command that changes them
  unassign  Remove a live assignment, so that the one of the config or the built-in one counts again for the runs that start from now on. Without `--repo` the assignments for single repos stay, and are printed
  run       Run a command with a place in a pool, so that it takes turns with the steps and the other commands that use the pool, whoever starts it: an agent, a merge or a person. It waits in line and says on stderr who has the place, runs the command and gives the place back. In a run whose tree or queue item has the pool's place already, the command starts at once. Exits with the command's exit code (128 + the signal when one ended it, 127 when there is no such command), or 75 when `--max-wait` runs out
  help      Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help
```

## conductor queue pool list

```text
Show every pool: its size and where that comes from, and who has or waits for a place, each with its ticket or workflow, and which workflows use it: set live, by the config or built in. Needs no running queue runner

Usage: conductor queue pool list [OPTIONS]

Options:
      --json
          Output JSON: `pools` and `unpooled`, as in `GET /api/pools`, `assignments`, as in `GET /api/pool-assignments`, and `waiter_ranks`, where each waiter stands in line

  -h, --help
          Print help
```

## conductor queue pool set

```text
Give a pool another number of places, from the runner's next poll on. The size outlasts `queue stop` + `queue run` and wins over the config until `queue pool reset` or the end of `--for`. Lowering it stops nothing: whoever has a place keeps it until it is done. More `agent` places use up the Claude usage window faster, so that one also prints the latest usage reading

Usage: conductor queue pool set [OPTIONS] <POOL> <CAPACITY>

Arguments:
  <POOL>
          The pool, as `queue pool list` shows it: `agent`, `merge:<repo>/<base>`, or a pattern such as `merge:*` (quote it), whose size each pool it sizes gets. `external` has no limit, so its size can't be set

  <CAPACITY>
          The number of places. 0 holds the pool: nobody gets a new place. (Only in the config does 0 count as 1)

Options:
      --for <DURATION>
          Go back to the config's size by itself after this long: 30m, 2h, 1d (at most 30 days). Without it the size lasts until `queue pool reset`

  -h, --help
          Print help
```

## conductor queue pool reset

```text
Give a pool its size from the config back, as the queue runner last recorded it when it started

Usage: conductor queue pool reset <POOL>

Arguments:
  <POOL>
          The pool or pattern whose size was set live

Options:
  -h, --help
          Print help
```

## conductor queue pool assign

```text
Choose the pool in which a workflow's runs take their places, for the runs that start from now on. It outlasts `queue stop` + `queue run` and wins over the config until `queue pool unassign` or the end of `--for`. A run keeps the pool it started with. Of several assignments the most specific wins: a workflow in one repo, a workflow, `*` in one repo, `*`. Prints those that still win over the new one, with the command that changes them

Usage: conductor queue pool assign [OPTIONS] <WORKFLOW> <POOL>

Arguments:
  <WORKFLOW>
          The workflow, such as `review-pr`, or `*` (quote it) for every workflow without an assignment of its own

  <POOL>
          The pool, or `none`: those runs take no place. Runs that the queue starts always have a pool

Options:
      --repo <REPO>
          Only for runs in this repo

      --runs <RUNS>
          Which runs: those the queue starts, those started outside it, or all. A run started outside the queue takes one place per agent step, ahead of the queue's own

          Possible values:
          - queue:   The runs the queue starts
          - outside: The runs started in any other way
          - all:     Both

          [default: outside]

      --capacity <N>
          Give the pool this many places. Needed for a pool that doesn't exist yet; on another it is `queue pool set`, with the same `--for`

      --for <DURATION>
          Go back to the config's or the built-in assignment by itself after this long: 30m, 2h, 1d (at most 30 days). Without it the assignment lasts until `queue pool unassign`

  -h, --help
          Print help (see a summary with '-h')
```

## conductor queue pool unassign

```text
Remove a live assignment, so that the one of the config or the built-in one counts again for the runs that start from now on. Without `--repo` the assignments for single repos stay, and are printed

Usage: conductor queue pool unassign [OPTIONS] <WORKFLOW>

Arguments:
  <WORKFLOW>
          The workflow, or `*` (quote it)

Options:
      --repo <REPO>
          Remove the assignment for this repo

      --runs <RUNS>
          For which runs to remove it

          Possible values:
          - queue:   The runs the queue starts
          - outside: The runs started in any other way
          - all:     Both

          [default: all]

  -h, --help
          Print help (see a summary with '-h')
```

## conductor queue pool run

```text
Run a command with a place in a pool, so that it takes turns with the steps and the other commands that use the pool, whoever starts it: an agent, a merge or a person. It waits in line and says on stderr who has the place, runs the command and gives the place back. In a run whose tree or queue item has the pool's place already, the command starts at once. Exits with the command's exit code (128 + the signal when one ended it, 127 when there is no such command), or 75 when `--max-wait` runs out

Usage: conductor queue pool run [OPTIONS] <POOL> -- <COMMAND>...

Arguments:
  <POOL>
          The pool, as `[step_pools]` names one, such as `simulator`. One without a size has one place. Not `agent`, `check` or `merge`, which are the queue's own

  <COMMAND>...
          The command and its arguments, after `--`. The pool list shows the program's name and none of the arguments

Options:
      --max-wait <DURATION>
          Give up after waiting this long: 30s, 10m, 2h, 1d (at most 30 days). The command then doesn't run, and the exit code is 75. Without it, it waits as long as it takes

      --label <TEXT>
          What the command is for, such as "Test the parser". The pool list and `queue status` show it in front of the program's name, cut to 80 characters. Everyone who can see the pool list sees it, so it must not hold a secret. Without it, a command started outside a run in a registered worktree shows that worktree

  -h, --help
          Print help
```

## conductor queue service

```text
Run the queue runner as a launchd user agent, which starts it at every login (macOS)

Usage: conductor queue service <COMMAND>

Commands:
  install    Run the queue runner as a launchd user agent: now, at every login, and again after it exits with an error (macOS)
  uninstall  Stop the queue runner as `queue stop` does, wait for it to exit, and remove the launchd agent. A runner started without the agent is left alone
  status     Show whether the queue runner's launchd agent is installed and running, its pid, build, whether that build is older than the installed conductor, and its log. Exits 0 in every state: read `--json`
  help       Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help
```

## conductor queue service install

```text
Run the queue runner as a launchd user agent: now, at every login, and again after it exits with an error (macOS)

Writes ~/Library/LaunchAgents/com.devinrosen.conductor-queue.plist and starts the agent, which runs `conductor queue run --foreground` with the installed conductor's full path. Run again, it replaces the installed agent.

A runner that is running, started without the agent or by it, is asked to stop first, as `queue stop` does, and waited for up to 120 seconds; runs under way go on. When it doesn't exit, nothing is installed.

The agent stores a PATH, and CONDUCTOR_HOME when it is set, but no other variable. After `queue stop` the runner stays down until `queue run` or the next login; `queue run` then starts the agent. The runs it started go on when it stops. Its log is ~/.conductor/logs/queue-runner.log.

The agent runs only while you are logged in on the Mac. Run `queue service uninstall` before you delete a conductor home: launchd starts the runner again after an error.

Usage: conductor queue service install

Options:
  -h, --help
          Print help (see a summary with '-h')
```

## conductor queue service uninstall

```text
Stop the queue runner as `queue stop` does, wait for it to exit, and remove the launchd agent. A runner started without the agent is left alone

Usage: conductor queue service uninstall

Options:
  -h, --help
          Print help
```

## conductor queue service status

```text
Show whether the queue runner's launchd agent is installed and running, its pid, build, whether that build is older than the installed conductor, and its log. Exits 0 in every state: read `--json`

Usage: conductor queue service status [OPTIONS]

Options:
      --json
          Print the status as JSON

  -h, --help
          Print help
```
