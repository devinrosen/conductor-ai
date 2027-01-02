# The milestone queue runner

Part of the milestone queue ([#3146](https://github.com/devinrosen/conductor-ai/issues/3146)).
`conductor queue add|status|remove|move|clear` manage the queue; this page covers the runner
(#3495) that works through it, the merges (#3496) of what it approves, and the retry (#3497) of
what fails. [How it is built](#how-it-is-built) says which parts are runkon's and which are
conductor's, and [Upgrading from 0.34](#upgrading-from-034) how to get from there to 0.36.0 or
later.

**Words and stored values.** An item that stopped is shown as *failed* (something broke or didn't
pass: retry it), *sign-off* (its PR needs a person's approval, in a repo whose `verify-and-merge`
can't ask at its gate: see [Sign-off](#sign-off)), *waiting* (it only waits behind
another item, or it failed and a person marked it as being fixed: see
[Retry after another item, and being fixed](#retry-after-another-item-and-being-fixed)) or *already-fixed* (its run found the ticket already fixed on the base: a person
confirms and closes it, see [Already fixed](#already-fixed)) or *not-ready* (its check found the
ticket not ready before it started: see
[Checking tickets before they start](#checking-tickets-before-they-start)). The database and the
JSON store all five as the state `parked`, and the notification is `queue.item_parked` (#3848), or
`queue.items_not_ready` for the not-ready ones. An item closed as
already fixed is `closed`: finished, with no PR merged. An item a `[[queue.finish_on_approve]]` rule
matches is `handed_off` once approved: finished for the queue, its PR left for a person to merge
(see [Finishing without merging](#finishing-without-merging)).

## Commands

- `conductor queue run` starts the runner: one process per machine. With the runner's launchd
  agent installed ([Start the runner after a reboot](#start-the-runner-after-a-reboot)) it starts
  the agent, and otherwise a detached process. If one is already
  running it says so, cancels a pending stop and clears a usage hold (see
  [Admission holds](#admission-holds)), so the next launch is checked again; a new runner clears
  the hold when it starts. `--foreground` runs the loop in the current
  process (what the detached process and the agent run; handy for debugging). Output goes to
  `~/.conductor/logs/queue-runner.log`, which moves to `queue-runner.log.1` at the runner's start
  when it is over 10 MB.
- `conductor queue stop` asks the runner to stop starting items and exit at its next poll.
  Runs already started live in their own processes and keep going. The runner exits with 0 and
  stays down until `queue run` or, with its launchd agent installed, the next login; a new runner
  picks the runs up again. Until then nothing records a run that ends or merges an
  approved PR; to hold the queue and keep the runner up, pause it instead. A pause is stored, so a
  paused queue is still paused after a reboot: `queue pause` is the way to hold the queue across
  one. `queue status` says since
  when the queue is stopped. Runs started outside the queue still get their places in their pools,
  for their script steps and for the agent steps of an assigned one (see
  [Runs outside the queue in a pool](#runs-outside-the-queue-in-a-pool)).
- `conductor queue pause [--reason <text>] [--for <duration>] [--let-merges-finish] [--in-flight]
  [--except <ticket>...]` holds the queue without stopping the runner, and `conductor queue resume`
  ends the pause (see [Pause and resume](#pause-and-resume)).
- `conductor workflow pause <run> [--reason <text>]` pauses one run at its next step, and
  `conductor workflow resume <run>` goes on with it (see [Pausing a run](#pausing-a-run)).
- `conductor queue pool list [--json]` shows the pools with who has and who waits for a place, and
  `conductor queue pool set <pool> <n> [--for <duration>]` and `conductor queue pool reset <pool>`
  change how many places one has while the runner goes on (see
  [Changing a pool's size live](#changing-a-pools-size-live)).
- `conductor queue pool assign <workflow> <pool>` and `conductor queue pool unassign <workflow>`
  choose the pool that a workflow's runs use (see
  [Which workflows use which pool](#which-workflows-use-which-pool)).
- `conductor queue pool run <pool> [--max-wait <duration>] [--label <text>] -- <command…>` runs a
  command with a place in a pool, from a step, an agent's tool call, a merge or a terminal (see
  [A pool place around a command](#a-pool-place-around-a-command)).
- `conductor queue branch-suites <repo> --base <branch> [--run | --accept] [--json]` shows the
  device suites of a base branch, runs them again or accepts their failure (see
  [Device suites on the base branch](#device-suites-on-the-base-branch)).
- `conductor queue show <ticket> [--json]` shows everything about one item: its state, what it
  waits for, why it failed, the running steps, its review and the commands that can come next.
  It only reads (see [Showing one item](#showing-one-item)).
- `conductor queue status` shows the runner (PID, heartbeat age, a pending stop, the queue
  pause, the pool sizes set live, a ticket-run
  admission hold, the last error) above the items. A refused merge's hold shows on the
  approved items it holds (see **Held starts** below). `--json` and `conductor_queue_status` carry the same in
  a `runner` object. For a `gated` or `merging` item whose run waits for a person, WAITS ON names
  the gate and the command that approves it, and the JSON has a `waiting_gate` object (`run_id`,
  `step_id`, `step_name`, `gate_type`, `prompt`, `waiting_since`; `null` otherwise). `run_id` is
  the run to answer, a child run's when the gate is in one, and `step_id` the gate an answer has
  to name. `conductor workflow gate-approve --ticket <repo>#<n> --step-id <step_id>` (and
  `gate-reject`; `ticket` in `conductor_approve_gate` and `conductor_reject_gate`) answers it
  without the run ID: conductor looks up which of the item's runs, or of their child runs, holds the
  gate. A refused answer changes nothing and lists every gate that waits in those runs, or says
  `<repo>#<n> has no gate waiting: it is <state>`. For an item whose run waits for a place in a pool (see
  [Gates and slots](#gates-and-slots)), WAITS ON names the pool and the step:
  `waiting for a free slot (fix-verify)` for an agent step, `waiting for simulator (verify)` for a
  script step with a pool of its own. When a person just answered a gate of the run, it says
  `answered at gate <gate>; waiting for a free slot` (or `…; waiting for simulator (verify)`). The
  JSON has a `waiting_for_slot` object (`null` otherwise): `run_id`, `pool` (`agent` for a free
  slot), `step`, `answered_gate` (`null` when no gate is involved), `step_name` (the answered gate,
  else the step) and `answered_at` (the time of that answer, else when the wait began). A ticket
  run's item is `running` (no person is needed); a merge stays `merging`. For a `ready` item held by a merge into its
  base (see [Merging](#merging); one that continues its run isn't), WAITS ON says `waiting for #298 to merge`, and the JSON has a
  `waiting_for_merge` object (`repo`, `ticket`, `base_branch`, `state`, `pr_number`; `null`
  otherwise; a repo with `start_during_merges` on has no such hold, see
  [Starting while a merge is pending](#starting-while-a-merge-is-pending)). A `merging` item whose
  gate was answered while another PR merges has the same
  object, and WAITS ON says `answered at gate <step>; waiting for #298 to merge`. A `pending`
  item retried with `--after` says `waiting on alpha#362 to merge, then <start over | resume
  from step <step> | merge again>`, and the JSON has a `waiting_after` object (`item_id`, `repo`,
  `ticket`, `state`, `action`, `from_step`; `state` is `null` once that item left the queue). A
  failed item marked as being fixed shows as `waiting` and says `being fixed: <note> (until
  HH:MM)`, and the JSON has a `being_fixed` object (`note`, `since`, `until`) while the mark
  counts; both are `null` otherwise.
  - **Held starts** (#4098). The runner can hold the next start of an item, its ticket check, run
    or merge, for a reason of its own: `waiting for a place in check`, `alpha#5's run just ended`,
    `the new main is being brought into the approved PRs`, `building conductor from
    release/0.53.3` and `the build of release/0.53.3 failed; waiting for conductor-ai#123's retry`
    ([A build of the base branch](#a-build-of-the-base-branch)), or what the usage check said. WAITS ON
    shows the reason (after `its check that the ticket is ready:` for a check, and before `, then
    resume from step <step>` for a resume), and the item's `wait` in `--json`,
    `conductor_queue_status` and `GET /api/queue` is `{"resource": {"kind": "start_held",
    "reason"}}`. A more specific wait comes first: a blocker, a merge, a slot, the queue pause, a
    stopped runner, and the usage hold of a `ready` item. The runner stores its reasons at the
    start of each poll, so one can appear, or go, a poll late. A stopped runner's reasons aren't
    shown.
  - **`run_status`.** Each item in `--json`, `conductor_queue_status` and `GET /api/queue` has a
    `run_status`: the status of a `running`, `preparing`, `merging` or `gated` item's own run
    (its `prepare-merge` run, `prepare_run_id`, while `preparing` or gated during prepare; its
    merge run, `merge_run_id`, while `merging`), read from the run each time; `null` for any other
    state. Only the runner changes an item's state, so while it is stopped (or until its next
    poll) an item can stay `running` or `merging` after its run ended (#3951). Then
    `run_status` is terminal (`completed`, `failed`, `cancelled` or `stopped`) and WAITS ON
    says `run completed; the runner will update it`, with STATE in muted grey. A `gated` item
    whose gate was answered and whose run went on (`run_status` `running`) says `gate answered
    and the run went on; the runner will update it`. Nothing is written: the runner moves the
    item when it next runs. With no runner, the runner line says `Queue runner: not running
    (start it with `conductor queue run`); states shown may lag behind their runs until it
    runs`.
  - **`running_step`.** The same three also have the step at work in the item's own run or a run
    below it (#4123): `run_id`, `workflow`, `step_id`, `step_name`, `role`, `started_at`, and for a
    script `progress` (`doing`, and maybe `done` and `total`) and `last_output_at`. It is `null` when
    no step is at work, such as at a gate or while the run waits for a place in a pool. Of several
    steps at once, one that reported progress goes first, then the latest started. WAITS ON shows
    the progress of a script that [reports it](workflow/language.md#script), with the local time of
    its last output: `verify: UI tests · 43 of 74 (last output 14:03:12)`. It shows where the column
    would be `-`, and after an outside wait or a slow or stalled notice. A script that says it
    waits quietly adds it: `…; waits quietly for CI checks until 14:20`. One that waits for a
    person shows `a person: <its message>` instead (#4616). `running_step.script_wait` has the wait
    (`kind` `person` or `quiet`, `message`, `since_at`, and `until` for a quiet one), else `null`.
  - **`needs_person`.** Each item in `--json`, `conductor_queue_status` and `GET /api/queue` has
    a `needs_person` boolean. It is true when the item's run or merge waits at a gate a person
    has to answer (`waiting_gate` is set), when it failed, when it needs a sign-off, when its
    run found it already fixed (`already_fixed` is set), and when a script step of its run says
    that it waits for a person (`running_step.script_wait` is a `person` wait, #4616; its
    `person_request` is a `script_wait` with the script's message, and its state stays `running`). It is
    false for everything else: a gate that was answered (the item waits for a slot or a merge),
    a gate conductor decides itself (`pr_checks`, `quality_gate`), an item that only waits
    behind another one, a `pending` item that waits for another to merge before it retries
    (`waiting_after` is set) and a failed item marked as being fixed (`being_fixed` is set; see
    [Retry after another item, and being fixed](#retry-after-another-item-and-being-fixed)).
    One function in conductor-core decides it, and `queue wait` and the
    colors below use the same one. The runner's `queue.item_parked` and `queue.empty`
    notifications don't call it: they report only failed, sign-off and already-fixed items, which
    always need a person, so they never report an answered gate. `state` doesn't change when a
    gate is answered, so a client that asks whether to bother a person should read
    `needs_person`, not `state`.
  - **Finished items** (`merged`, `closed`, `handed_off` and `cancelled`) are hidden, and the last line counts them, for
    example `24 finished items hidden (use --all to show them)`. `--all` shows them.
    `conductor_queue_status` leaves them out too and returns their count in `finished_hidden`;
    its input `all: true` returns every item. `--json` always has every item.
  - **Color.** On a terminal the color follows `needs_person` first: red when the item needs a
    person to fix or sign off (`failed`, `sign-off`), yellow at a gate a person has to answer
    (`gated`, and `merging` while its run waits at one) and for an `already-fixed` item to confirm. Otherwise it follows the shown state:
    the default color for `ready`, `approved` and
    `prepared`, cyan in progress (`running`, `preparing`, `merging`, and `gated` at a gate conductor decides
    itself), and dim when there is nothing to do for it now (`pending`, `waiting`, `merged`,
    `closed`, `handed_off`, `cancelled`). Piped output and `NO_COLOR` have no
    color. `--color always` or `--color never` overrides both (the default is `auto`). `--json`
    never has color.
- `conductor queue status` shows less when asked (#4516); without these options the text and
  the JSON are what they always were. `--repo <slug>` (repeat it for more repos) keeps only those
  repos' items, and an unknown repo is an error. `--base <branch>` keeps only the items with that
  base branch, such as `release/1.2.0`; a base with no items gives an empty list. `in_flight` and
  the branch suites (`branch_suites` in the JSON) follow both. `--open` leaves the finished
  (merged, closed, handed_off and cancelled) items out of `--json`, as the text form already
  does. `--brief` prints one line per unfinished item below the runner and watch-mode lines: its
  place, ticket, state, the current step and how long it has been at it, and the reason or
  question cut to 120 characters. With `--json` it gives `runner`, `watch_mode`, `in_flight` and,
  per unfinished item, `ticket` (`<repo>#<n>`), `state` (the word the STATE column shows),
  `base_branch`, `pr`, `run_id`, `step`, `step_secs`, `needs_person`, `reason` and `cost_usd`.
  `--open` and `--brief` can't be used with `--all`. The `runner` object and `watch_mode` are in
  every JSON form, and the filters can be combined. `conductor_queue_status` takes the same as
  `repo`, `base`, `open` and `brief`; `open` changes nothing there, because the tool leaves the
  finished items out anyway and counts them in `finished_hidden`.
- `queue status --server <name>` shows the queue of another machine's conductor server in the same
  forms (#4809), and `needs-you --server <name>` what needs a person there. `conductor server
  remote add` connects it. `branch_suites`, `agent_may` and `agent_handling` are left out, and
  `--all` is refused, because that server sends only its unfinished items. `conductor_queue_status`
  and `conductor_needs_you` take `server`, without `finished_hidden` then. See
  [Reading another machine's queue](user-guides/two-machines.md).
- `queue status` lists only the **current** base branches in its `Device suites on base
  branches:` block and its `branch_suites` key, unless asked for every one (#4782). A base is
  current when an unfinished queue item has it as its base branch, a run of its suites is going
  on (`run_id`) or starts again later (`retry_after`), or its merges are held (`hold`). The text
  form, `--brief`, `--open` and `conductor_queue_status` without `all` list only the current
  bases; `--all`, `--json` without `--open` or `--brief`, and `conductor_queue_status` with
  `all: true` list every base on record, with the same fields. It is worked out from the database
  at each call, and no row is deleted. With no current base the `branch_suites` key is left out,
  and the text ends the block with how many bases it left out, such as `11 bases with nothing to
  do left out (--all shows them)`; with no base on record there is no block. `--repo` and
  `--base` narrow the list and the count alike.
- `GET /api/queue` of `conductor server run` shows the queue for the iPhone app, from the database
  alone, so `waiting_on` and readiness can lag behind GitHub
  ([differences](user-guides/getting-started-web.md#the-milestone-queue)). It is runkon's view of
  the queue with conductor's fields beside it (#4147): an item's fields that this page names are in
  the item's `detail`, and those of `runner` in `runner_status`. `?items=all` adds the finished
  items, and `GET /api/queue/{item_id}` returns one item, open or finished.
  The API can also add, move, remove and retry items, pause the queue and stop the runner
  ([routes](user-guides/getting-started-web.md#changing-the-queue)), and
  `POST /api/tickets/sync[?repo=<slug>]` syncs the tickets of every repo, or of one, now
  ([ticket sync](user-guides/getting-started-web.md#ticket-sync)), with the queue's access rule.
- **A ticket conductor doesn't know yet** (#4404). `conductor queue add <repo> <ticket>...`, MCP
  `conductor_queue_add` and `POST /api/queue` first look up each ticket given. When one isn't in the
  database, for example an issue filed after the last ticket sync, the repo's tickets are synced
  once, however many of its tickets are unknown, and then the tickets are added. A ticket still
  unknown after that is refused, and nothing is added:
  `ticket <n> not found in <repo>: its tickets were synced just now and it has no open ticket <n>;
  nothing was added`. When the sync itself failed, the error says so instead:
  `ticket <n> not found in <repo>, and syncing its tickets failed: <error>; nothing was added`.
  Tickets that are known cause no sync. The sync fetches before it writes, with no transaction
  open meanwhile. In the API server it goes through the same per-repo sync as the timer and
  `POST /api/tickets/sync`, so it joins a sync of the repo that is running already. The server
  checks who may change the queue before it syncs: a caller that may not gets runkon's refusal,
  and nothing is fetched. A refused ticket gets a 422 `invalid_request`, as an unknown ticket did
  before.
- **Base** (#4146). `conductor queue add <repo> --milestone X.Y.Z` (MCP `conductor_queue_add`
  with `milestone`) targets the milestone's release branch, `release/X.Y.Z`, when `--base` is
  left out and that branch is on origin (asked with `git ls-remote`, so a branch cut elsewhere
  counts before a fetch). The add prints `base: release/X.Y.Z (the milestone's release branch)`
  first, and its report has `base_branch` and `base_note`. Without the release branch it is
  refused, adding nothing, with the command that cuts it
  (`git push origin origin/<default>:refs/heads/release/X.Y.Z`) or `--base <branch>` to choose
  one. When origin can't be asked (offline, failed authentication, no `origin`), the add fails,
  adding nothing, and says which option gets past the lookup.
  `--base <the repo's default branch>` is refused while the release branch exists, unless
  `--force-base` (MCP `force_base: true`); any other `--base` is used as given. The base is
  chosen before the milestone is listed, so a refusal writes nothing. Named tickets (no
  `--milestone`) still default to the repo's default branch, and `--force-base` does nothing
  for them. Every add report has `base_branch`, the base used; `base_note` is there only when
  the add chose the base itself. A `--base` that origin doesn't have, other than the default
  branch, is refused, adding nothing, unless `--after-release` is given (#3819).
- **After a release** (#3819). `conductor queue add <repo> --milestone X.Y.Z --after-release
  X.Y.W` (MCP `after_release`) queues the next release's tickets to wait until release X.Y.W
  ships; see [Waiting for a release to ship](#waiting-for-a-release-to-ship).
- **Order** (#4023, #4036). `conductor queue add ... --before <ticket>` or `--after <ticket>` (MCP
  `conductor_queue_add` with `before` or `after`) puts the added tickets, as one block in the
  order given (a milestone in issue order), directly before or after a queued ticket instead of at
  the end. It is refused, adding nothing, when that ticket isn't queued or both are given; the
  tickets are added in their place in one transaction, so an anchor removed during the add fails
  it too.
  The report's `placed` (`placement` `before` or `after`, and `anchor`, `<repo>#<n>`) says where
  the tickets went; it is `null` when they went at the end or nothing was added.
  With `--after-release` (#4511) the tickets go at that place and wait for the release, and the
  anchor must be a queued ticket of the same repo and base:
  `conductor queue add conductor-ai 4600 --base release/0.48.0 --after-release 0.47.0 --after conductor-ai#4590`.
  `conductor queue move <ticket>... --before|--after <ticket>` (MCP `conductor_queue_move`, with
  `ticket`, one or several, and `before` or `after`) moves one or several tickets as a block, in
  the order given. Both refuse a move relative to one of the moved tickets, a ticket that isn't
  queued, and both or neither of before and after. `POST /api/queue/move` does the same with item
  ids: `{"items": ["<item_id>"], "place": {"before": "<item_id>"}}`, or `{"after": ...}`. The queue
  watcher sends `queue_changed` for the new order. Order matters only for items not yet started:
  moving a running, gated or merging item changes nothing until it is retried, and the runner's
  ready check still runs before any start.

  Two more placements need no anchor ticket (#4036). `--first` (MCP `first: true`, route
  `"place": {"before_unstarted": {"preparatory": ["check"]}}`) puts the tickets, as one block in the order given, directly ahead of the
  first item not yet started, which means `pending` or `ready`. Items that have started (running,
  gated, approved, merging) keep their places, and so do parked, failed and finished ones; a
  parked item ahead of that point stays ahead after its retry. When no other pending or ready
  item is left, the block goes at the end. The route's plain `"first"` goes ahead of the started
  items too. `--last` (MCP `last: true`, route `"place": "last"`)
  puts the block behind every item; for `queue add` that is the default, so `--last` only makes
  it explicit. Both work with `queue add` and `queue move`, the MCP tools and, for `move`, the
  route. Exactly one of `before`, `after`, `first` and `last` may be given (at most one for an
  add): more is refused before anything is written, so nothing changes. The result says where
  the tickets went: `Moved alpha#3 first, ahead of every item not yet started`, `Moved alpha#3
  last`, `Placed first`, and in the add report `placed` is `{"placement": "first"}` or
  `{"placement": "last"}`, with no `anchor`. A ticket placed first still gets its ready check
  before it starts and still waits on its blockers (`waits on` in `queue status`).
- `conductor queue remove <ticket>...` removes items, all or none. It is refused while an item's
  run, gate or merge is in flight (cancel the run first), and while its ticket is being checked
  (wait for the check, or cancel its run; #4148). An item whose own run has ended
  (cancelled, failed with no resume coming, completed, stopped) can be removed at once, even with
  the runner stopped and before it moves the item. A run whose engine died hasn't ended: start
  the runner to resume it (see [After a restart](#after-a-restart)), then cancel it. An
  `approved` item whose merge is held (`queue hold`) hasn't started its merge, so it can be
  removed.
- `conductor queue clear [--repo <slug>] [--yes] [--json]` removes every pending, ready, failed
  and waiting item (only that repo's with `--repo`). Items whose run, gate, merge or ticket check is
  in flight are kept and listed (cancel the run first to remove one). An item whose own run has ended is
  removed, as with `queue remove`, even with the runner stopped. Finished items are kept. Without
  `--yes` it only shows what would be removed. `--json` prints `removed`, `in_flight` and
  `dry_run`. A removed failed item's worktree stays, as with `queue remove`.
- `conductor queue wait` blocks until an item needs a person or nothing is left to run (see
  [Waiting for the queue](#waiting-for-the-queue)).
- `conductor queue milestone-report --milestone X.Y.Z [--repo <slug>] [--json]` shows how long a
  milestone took and where the time went (see [How long a milestone took](#how-long-a-milestone-took)).
  `conductor queue report` is its old name: it still works, gives the same output and says the new
  name on stderr.
- `conductor queue recap [--since <duration|time>] [--repo <slug>] [--json]` shows what happened
  since a time: what merged and what it cost, what waits for you, and what agents did (see
  [What happened since](#what-happened-since)).
- `conductor queue approve <ticket>` signs off on an item that `queue status` shows as `sign-off`.
  Only a repo on a pipeline base before 0.31.0 needs it; otherwise the merge asks at its gate, and
  the answer to that gate is the sign-off (see [Sign-off](#sign-off)). It also starts a ticket that
  its check held (see [Checking tickets before they start](#checking-tickets-before-they-start)),
  and a `pending` one that waits only for blockers that aren't synced tickets (see
  [When a blocker counts as done](#when-a-blocker-counts-as-done)).
- `conductor queue retry <ticket> [--from-step <step> | --close-as-fixed | --start-over |
  --use-finished-run] [--after <ticket>]` re-queues a failed item, or closes one whose run found it
  already fixed (see [Failures and retry](#failures-and-retry)). A failed ticket run resumes from
  the recommended step by default, and starts over only with `--start-over`. One whose run
  completed after it was parked is taken on from that run's result (`--use-finished-run`). For a failed or already-fixed item,
  WAITS ON in `queue status` shows the reason and the recommended retry command. With `--after` the retry
  waits for another queued ticket to merge first (see
  [Retry after another item, and being fixed](#retry-after-another-item-and-being-fixed)).
- `conductor queue recheck <ticket>` runs the ready check again on a ticket that hasn't started,
  also on one that passed (see
  [Checking tickets before they start](#checking-tickets-before-they-start)).
- `conductor queue answer <ticket> --body-file <file>` posts the answer to a held ticket's
  questions, syncs the ticket and checks it again, in one command (same section).
- `conductor queue fixing <ticket> --note <text> [--for <hours>]` marks a failed item as being
  fixed, and `conductor queue fixing <ticket> --clear` removes the mark (same section).
- `conductor queue hold <ticket> --after <other>` holds an unfinished item's merge until another
  queued ticket merges, and `conductor queue hold <ticket> --clear` ends the hold (see
  [Holding a merge until another ticket merges](#holding-a-merge-until-another-ticket-merges)).
- MCP: `conductor_queue_run`, `conductor_queue_stop`, `conductor_queue_pause` (`reason`, `for`,
  `let_merges_finish`, `in_flight`, `except`), `conductor_queue_resume`, `conductor_pause_run`,
  `conductor_queue_wait`,
  `conductor_queue_milestone_report` (`milestone`, `repo`), `conductor_queue_recap` (`since`, `repo`),
  `conductor_queue_pool_list`, `conductor_queue_pool_set` (`pool`, `capacity`, `for`),
  `conductor_queue_pool_reset` (`pool`), `conductor_queue_pool_assign` (`workflow`, `pool`, `repo`,
  `runs`, `capacity`, `for`), `conductor_queue_pool_unassign` (`workflow`, `repo`, `runs`),
  `conductor_queue_clear`
  (`repo`, `dry_run`), `conductor_queue_move` (`ticket`, `before`,
  `after`), `conductor_queue_approve`,
  `conductor_queue_retry` (with `after`), `conductor_queue_recheck` (`ticket`),
  `conductor_queue_answer` (`ticket`, `body`),
  `conductor_queue_fixing` (`ticket`, `note`,
  `hours`, `clear`) and `conductor_queue_hold` (`ticket`, `after`, `clear`). The plugin's `/conductor-queue-reset` skill walks through stopping,
  clearing and unpausing the queue with them, and its `/conductor-queue-watch` skill watches the
  queue with `conductor_queue_wait` and handles what needs a person.
- `conductor needs-you` (MCP: `conductor_needs_you`) lists what needs a person across repos:
  the queue's items at a gate, failed, held for sign-off, not ready or already fixed, with gates
  and failed runs outside the queue and agent questions (see
  [What needs you](user-guides/getting-started-cli.md#what-needs-you)). A request that a gate asks
  has a `gate` object with the `run_id` and `step_id` to answer, `null` otherwise; it is the same
  object in an item's `person_request`.

## Waiting for a release to ship

While a release is finishing, the next milestone's tickets can be queued already (#3819):

```bash
conductor queue add conductor-ai --milestone 0.47.0 --after-release 0.46.0
```

MCP: `conductor_queue_add` with `milestone` and `after_release`. Named tickets take
`--base release/<version>` instead of `--milestone`. The base is `release/<the milestone>` and
needn't exist yet: the add prints `base: release/0.47.0 (the milestone's release branch, cut
when release/0.46.0 ships)` and its report has `after_release`. `--before` or `--after
<ticket>` (MCP `before` or `after`) places the new tickets, and `--after-release` sets what they
wait for (#4511). Refused, adding nothing:

- With `--after-release`, a `--before` or `--after` ticket that isn't a queued ticket of the same
  repo and base (`release/<the milestone>`, or `--base`) as the new tickets.
- `--after-release` with named tickets and no `--base`, or a `--base` that isn't
  `release/<version>`, or the release the tickets go into.
- A release that neither origin nor the queue knows (#4742). Origin knows it by its branch
  `release/<version>` or its tag (`v<version>` unless `[release] tag` names it otherwise, see
  below). The queue knows it when an unfinished item of the same repo has the base
  `release/<version>`, and is asked first. Items of another repo, or only merged, closed,
  handed-off or cancelled ones, don't count. The message says that neither knows it.
- An add that would make releases wait for each other in a circle, such as 0.52.3 after 0.53.0
  while 0.53.0's items wait for 0.52.3. The message names the releases of the circle: `releases
  can't wait for each other in a circle (0.52.3 → 0.53.0 → 0.52.3)`.
- Without `--after-release`, a `--base` that origin doesn't have.

**Waiting.** The items stay `pending` and start nothing: no ready check, no worktree, no run.
`queue status` shows `waiting for release/0.46.0 to ship: <where it is>`, such as `release PR #12
is open`, `release PR #12 merged, waiting for tag v0.46.0 on main` (the release's tag, see below)
or `no release PR from release/0.46.0 into main yet`; the JSON has `waiting_for_release`. Its runner section has a
`Release <repo> <version>` line for each release it watches, and the JSON `releases`, with
`state`, `shipped`, `ready`, `open_issues`, `not_queued` and `waiting`. They hold nothing else:
items of other repos and other bases start as before.

**Shipped** means the release PR from `release/<version>` into the default branch merged and its
tag is on the default branch: the tagged commit itself or an earlier one, so a tag on a later
commit of the default branch counts. A release PR closed without merging keeps the items
waiting. The runner checks at most once a minute. Once it shipped, it fetches the default branch
and pushes it as the new branch, then starts the first waiting item from it. The shipped
release's branch isn't needed: the `release` workflow deletes it after the merge (#4783), and the
runner knows the release by its merged PR and its tag. An `--after-release` add in the short time
after the branch is deleted and before the tag is pushed is refused as a release origin doesn't
know; run it again once the tag is there. A branch that exists
already is taken as it is when it contains the shipped release's tag. One that lacks it is never
moved: its items park with the reason, `release/0.47.0 exists but lacks the shipped release
v0.46.0 (its head is ...); merge origin/main into it, or delete it so the runner cuts it again,
then \`conductor queue retry\``.

When it starts an item's base, the runner marks the item's wait in its payload as shipped, with the
time it saw the release ship (#4700): `"after_release": {"version": "0.51.0", "shipped": true,
"shipped_at": "2026-12-30T22:24:31Z"}`. The milestone report ends the item's wait there
(`waits for release`, see "How long a milestone took"). An item marked shipped before #4700 has no
`shipped_at`.

**The release's tag** is `v<version>` unless `[release] tag` in the registered checkout's
`.conductor/pipeline.toml` names it otherwise (#4476). A repo that tags each crate, such as
runkon's `<crate>-v<version>`, names one crate's tag:

```toml
[release]
tag = "runkon-flow-v{version}"
```

The value must contain `{version}`, which is replaced by the release's version; a value without it,
or with characters a tag can't hold, is refused with an error naming `[release] tag`. The queue
reads it from the registered checkout (`repo.local_path`), not the release branch, and uses it for
the shipped check, for `queue add --after-release`, and in the `queue status` and parked-item
messages. See [Settings: `[release]`](../pipeline/README.md#settings-release).

Releases chain: `--after-release 0.47.0` for the 0.48.0 milestone waits while 0.47.0's own items
wait for 0.46.0, so two releases can be queued behind a third. The release in between needn't
exist on origin while its own items are queued (#4742): the runner cuts `release/0.47.0` when
0.46.0 ships, and `release/0.48.0` when 0.47.0 ships. If all of 0.47.0's items are removed or
cancelled before its branch is cut, the items that wait for it stay `pending`, and `queue status`
says `waiting for release/0.47.0 to ship: nothing in the queue goes into release/0.47.0 any more,
and origin has neither release/0.47.0 nor tag v0.47.0`. Add items for it, or remove the waiting
ones.

**Ready to ship.** For each release branch with queued items, the runner reads its milestone. When
its last open issue closes, `queue.release_ready` fires once, even with other items waiting in the
queue (`queue.empty` doesn't come while they wait). Without a milestone, the release is ready once
all its items merged or were closed. An issue added to the milestone afterwards is listed as `open
but not queued`, and its close announces the release again. `queue wait` returns
`release_ready` (13) for it too, once per release and set of issues, while the next release's
tickets still wait for it ([A release ready to ship](#waiting-for-the-queue), #4748).

**Shipping with open issues** is a person's decision, and doesn't hold the next release: its items
start, and `queue.release_started` warns, naming the open issues.

**Which releases are watched** (#4478). A release that unfinished items wait for
(`--after-release`), or that an unfinished item targets, is watched as above. A release whose
items have all merged or been closed is watched only if its last item finished while this runner
was up, and for at most 3 days after that. It stops being watched once it was announced as ready,
its milestone is closed, or it shipped. So a runner that starts on a long history of finished
releases asks GitHub nothing about them, and `queue.release_ready` is never sent for a release
that finished before the runner started. The releases found shipped are remembered across restarts
(in `_conductor_meta`, key `queue_shipped_releases`), so a restart doesn't check them again.

The lookups (the release PR, the tag and the milestone, and for a release with no PR whether origin
has its branch or tag) run on a thread of their own, one batch at
a time, so a slow GitHub never holds up the poll: the runner goes on heartbeating, and `queue
status` shows it running. A batch starts no new release after 30 s, and the ones it didn't reach go
first in the next. Each batch logs `queue: release watch checked N of M releases in X s`.

**A ticket moved to another milestone** while queued is flagged in `queue status` (`now in
milestone <title>`; JSON `milestone_mismatch`), not moved: remove it and add it again to move it.

**A pipeline base that needs a newer conductor.** Before an item starts, the runner reads the
`min_conductor` of the pipeline base its branch pins. When it is newer than the runner, the item
waits, `queue status` says `install conductor <version>, then \`conductor queue run\``, and
`queue.needs_conductor` fires once. After installing it, `conductor queue run` on that version
starts the items.

## Queueing the release itself

The release can be queued too, once its tickets are (#4454). The runner starts its `release`
workflow when the milestone is done, beside the queue's other work:

```bash
conductor queue add conductor-ai --release 0.56.0
conductor queue remove conductor-ai --release 0.56.0
```

**When it starts.** Once the [release watch](#waiting-for-a-release-to-ship) finds the release
ready (its milestone has no open issue, or, without a milestone, all its items merged or were
closed), every queued item of the repo on `release/<version>` has merged, been closed or been
cancelled, and the queue isn't paused. Items of other repos and other bases don't hold it, and it
doesn't hold them. The runner checks at most once a minute. A start that fails for a passing
cause (a usage limit, a full pool) is tried again a minute later.

**Refused, adding nothing** (exit 27): a version that isn't a plain version, a repo without a
`release` workflow, a release that shipped already, one queued already, and one that origin has
no `release/<version>` branch for while no queued item goes into it. `--release` takes no tickets
and none of the options of a ticket's item (`--milestone`, `--base`, `--after-release`,
`--workflow`, `--before`, `--after`, `--first`, `--last`, `--force`, `--force-base`,
`--no-check`); `queue remove --release` with tickets is refused too. Both are usage errors
(exit 2).

**Its worktree** is `chore-release-<version>`, cut from `release/<version>` when it doesn't exist.
One that exists is checked first, and never reset:

- clean and at the tip of origin's `release/<version>`: used as it is;
- clean and behind it: fast-forwarded;
- with uncommitted changes, or commits that origin's branch doesn't have: the release fails with
  the reason, which names the worktree and lists the changes or commits, and the worktree stays as
  it is. Commit, push or drop them, then remove the release and add it again.

**Its gate** is a person's in every [watch mode](#watch-modes-and-the-agent-policy): it is in
`needs-you`, and an agent's answer to it is refused, as for a release started by hand.

**Where it shows.** `queue status` prints where it is on the release's line: `queued, starts when
#41 and #42 are closed`, `queued, starts when its milestone is done and its items for
release/0.56.0 have merged`, `running (run <id>)`, `running (run <id>), waits at its gate for a
person`, or `failed, <reason> (run <id>)`. In `queue status --json` (`runner.releases[].queued`)
and `GET /api/queue` (`runner_status.releases[].queued`) it is an object with `id`, `added_at` and
`state`, one of `{"kind": "waiting"}`, `{"kind": "running", "run_id"}` and `{"kind": "failed",
"run_id", "reason"}` (`run_id` is `null` when no run started). A release that isn't queued has
`null`. A queued release the runner hasn't looked up yet is listed with the state `not checked yet
by the queue runner`.

**When it fails.** Its run failed, was cancelled or stopped, or was rejected at its gate. Both are
`failed` in `queue status`, with the reason: the run's error, or `rejected at the gate: <the
note>`. A failed run is in `needs-you` once, as any failed run is; a rejected one isn't, since a
person rejected it. A resumed run (`conductor workflow resume <run_id>`) is followed again to its
end: the release shows as running, then done or failed. For a new run, remove the release and add
it again; the runner starts a new run once it is due. Removing a release whose run goes on leaves
the run alone, and the answer says so.

**Once it shipped** it leaves the queue, and the items queued with `--after-release <version>`
start as above. For conductor's own release they start only once the install pause has ended
([Pause and resume](#pause-and-resume)).

## Showing one item

`conductor queue show <ticket>` and the MCP tool `conductor_queue_show` give everything about one
queue item in one call (#4515), so that nobody has to put it together from `queue status`,
`workflow run-show` one nested run at a time and `workflow review-show`. `<ticket>` takes the
forms `queue retry` takes: `<repo>#<n>`, a bare number, a ticket ULID or a queue item ID. An
unknown or ambiguous ticket is an error, as there.

The text has these sections, in this order, and leaves out the ones that don't apply:

1. **The state** in one line: the ticket and title, the state in the word `queue status`'s STATE
   column shows, the base branch, the PR, the run and the cost; then the `display` label and the
   WAITS ON text.
2. **What it waits for:** the ready check's questions in full; or the gate with its run ID, step
   ID, the runs from the item's run down to the one with the gate, its whole prompt and whether an
   agent may answer it (`agent_may`); or the blockers, the item a `retry --after` or a merge hold
   waits for, and the release it waits to ship; else the WAITS ON text.
3. **Why it failed:** each run from the one that failed (the ticket run, or the `prepare-merge` or
   merge run of a failed merge) down to the run of the failed step, and that step's error.
4. **The running steps:** each run from the item's live run down to the deepest one, with the step
   at work in it and how long it has run.
5. **The review:** the newest finished review in the item's runs, with its verdict, the commit and
   each blocking finding's file, line and text.
6. **Next:** the commands that can come next, the recommended one first: the retry options, the
   gate's `gate-approve` and `gate-reject` with its run and step IDs, or `queue answer`, `queue
   recheck` and `queue approve` for a held ticket, or `queue approve` for a sign-off. When no agent
   may answer the item now, the heading says `(a person's)`.

The text cuts only the error, at 4,000 characters, and says how many more there are. The
questions and the prompt are never cut.

`--json` and `conductor_queue_show` return the same JSON, built by the same function, with
nothing cut:

- `shown_state`: the STATE word.
- `item`: the item exactly as `queue status --json` has it, with `agent_handling` and
  `agent_may`.
- `waits`: `null`, or an object whose `kind` is `check` (`questions`, `note`, `run_id`), `gate`
  (`path` of `{run_id, workflow}` from the item's run down, `run_id`, `step_id`, `step_name`,
  `gate_type`, `prompt`, `waiting_since`, `agent_may`), `blockers` (`waiting_on`, `after`,
  `release`) or `other` (`detail`).
- `failure`: `null`, or `chain` (each level's `run_id`, `workflow`, `step_name` and
  `child_run_id`) and the whole `error`: the failed step's error, else its result, else the
  error of the run that ended without a failed step.
- `running`: each level's `run_id`, `workflow`, `step_id`, `step_name`, `role`, `started_at` and
  `running_secs`; empty when nothing runs.
- `review`: `null`, or the review as `workflow wait` gives it (`run_id`, `pr_number`, `commit`,
  `approved`, `event`, `blocking`).
- `next`: each command with what it `does` and whether it is `recommended`.

It is read only: it reads the local database and records nothing. Unlike `queue status`, it
doesn't ask GitHub whether blockers merged, so the blockers are as the runner last stored them.

## Showing an item: stage and display

Each item in `GET /api/queue`, `conductor queue status --json` and `conductor_queue_status` has
four fields that let a client show it without knowing every queue state (#4264). The existing
fields stay as they are. Conductor says what a state means; the client decides how to draw it.

- **`stage`** places the item in a small set: `queued`, `checking`, `running`, `needs_you`,
  `approved`, `merging`, `done`, `failed` and `cancelled`. **The set is closed**: adding a value
  is a breaking API change, and every queue state, now and later, maps to one of these. A client
  that knows the nine values can place a `state` it doesn't know.

  | stage | items |
  |---|---|
  | `queued` | `pending` and `ready` (also one held by the pause, the usage limit or a blocker); parked `waiting` behind another item; parked `settling` before its re-check |
  | `checking` | `pending` or `ready` while its check that the ticket is ready runs |
  | `running` | `running`; `gated` at a gate conductor decides itself, or answered and waiting for a slot, in its ticket run |
  | `needs_you` | anything with `needs_person` true that didn't fail: a person gate, a sign-off, already fixed, not ready |
  | `approved` | `approved`, `preparing`, `prepared`; `gated` without a person need during prepare; parked `held` for a person to merge (it needs nothing from the queue) |
  | `merging` | `merging` |
  | `done` | `merged`, `closed`, `handed_off` |
  | `failed` | `failed`, or parked from its run or merge (not a hold), also while it is being fixed |
  | `cancelled` | `cancelled` |

- **`display`** is what a client shows for the item, in English for now:
  - `label`: short text for the STATE word `queue status` prints, such as `Preparing to merge`,
    `Ready to merge`, `Waiting on another item` or `Checking the ticket`.
  - `detail`: the WAITS ON text of `queue status` for the same item, from the same function
    (`queue::display::waits_on`); `null` where the table prints `-`. While a step of the item's run
    waits on something outside, it names the step, such as `waiting on GitHub: wait-for-pr-checks`
    ([The external pool](#the-external-pool)).
  - `tone`: `neutral` (queued, cancelled), `info` (checking, running, merging), `success`
    (approved, done), `attention` (needs you) or `danger` (failed).
  - `icon`: one token of `clock`, `check`, `run`, `merge`, `pool`, `gauge`, `link`, `alert` and
    `cross`. What the item waits on picks it first: `pool` for a place in a pool, `gauge` for the
    usage limit, `link` for a blocker or another item's merge. Otherwise the stage does: `clock`
    (queued), `run` (checking, running), `alert` (needs you), `check` (approved, done), `merge`
    (merging), `cross` (failed, cancelled). Each client maps a token to its own symbol, and shows
    its default symbol for a token it doesn't know.
- **`active_run_id`** is the item's live run, whichever phase it is in: the ticket run while
  `running` or `gated` (the `prepare-merge` run for a gate during prepare), the `prepare-merge`
  run while `preparing` and the merge run while `merging`. It is `null` when no run is live.
- **`run_ids`** lists the runs the item records, oldest first: its ticket run, then its
  `prepare-merge` and merge runs when it has them. A retry that starts over replaces the ticket
  run. A client matches a run to its item through these two fields, without knowing the phase
  fields.
- **`cost_usd`** (#3998) is what the item has cost so far, in US dollars: its ticket run,
  `prepare-merge` run and merge run, each with its child runs, the sum `conductor workflow
  run-stats` reports. It is `0` while nothing is recorded yet. Only an item that is `running`,
  `gated`, `approved`, `preparing`, `prepared`, `merging` or `merged` has it; for the other states
  the key is left out. A run that has ended counts its stored figure, the same sum. `queue wait
  --cost-cap` compares the same number with its cap.
- **`item_id` on pool entries.** In `GET /api/pools`, each holder and waiter that belongs to a
  queue item carries that item's `item_id`: a queue item holder (the merge lane's), or a run of
  the item, or a run below one, such as a `prepare-merge` run waiting for an agent or the item's
  check run. A [command](#a-pool-place-around-a-command) gets the item of the run in its `command`,
  by the same rule (#4808). An entry that belongs to no item has no `item_id`.

## Pause and resume

`conductor queue pause` holds the queue while the runner stays up (#4040). Runs in flight keep
going, unless `--in-flight` pauses them too; the queue stops starting new work.

- **What keeps going.** Each poll still records the runs that end and moves their items on
  (`running` to `gated`, `approved` or failed), resumes runs whose engine died, gives the runs that
  wait for a free slot their place, runs the base checks after a merge, retries the items whose
  `retry --after` wait is over, and heartbeats, so the runner keeps its claim. A run that waits for
  a usage limit to reset is resumed by its own waiter, as always.
- **What waits.** No ticket run starts, and no ticket check. Approved items wait too, unless the
  pause was given `--let-merges-finish`: then they still merge, so the queue drains.
- **`--reason <text>`** (at most 200 characters) is shown with the pause. **`--for <duration>`**
  (`30m`, `2h`, `1d`, at most 30 days) ends the pause by itself; without it the pause lasts until
  `conductor queue resume`. Pausing a paused queue replaces the pause.
- **`--in-flight`** (#3911) also pauses the run of each item under way at its next step: ticket
  runs, preparations and merges. The step that runs finishes first, as with
  [`workflow pause`](#pausing-a-run). The pause is asked for by `queue pause`. A run someone had
  paused before is left as it is, and the answer says so. The pause records only the runs it
  paused itself. `queue resume` resumes exactly those, before anything new starts, then lifts the
  pause. A run a person paused stays paused. A run that can't be resumed stays paused and
  recorded: the answer lists it (`failed_runs` in JSON and over HTTP, with the reason), and the
  next `queue resume` tries it again.
- **`--except <ticket>...`** (#3911) leaves the named tickets out, as `N` or `repo#N`. They start,
  go on and merge as usual, and go first in a pool's line. Every other item is held by the
  host's start check. A ticket no item has yet is left out once it is added. Under such a pause,
  the runs of other items that already started go on and may still get pool places, unless
  `--in-flight` pauses them too.
- **Both together.** `queue pause --except 4351 --in-flight` pauses everything but ticket 4351,
  runs in flight included. Without either option `queue pause` works as before.
- **Stored, not in the runner.** The pause has a table of its own, apart from the runner's lease.
  So it holds with no runner running, `queue run` leaves it in place, and it outlasts `queue stop`
  + `queue run`. A pause whose `until` has passed reads as no pause, with or without a runner.
- **Where it shows.** `queue status` prints `Queue paused since <since> [until <until>][:
  <reason>]` under the runner line, and each item it holds (a `pending` or `ready` item, and an
  `approved` one while merges wait) says `the queue pause (`conductor queue resume`)` in WAITS ON.
  The JSON (`--json`, `conductor_queue_status`) has it as `runner.pause`, and `GET /api/queue` as
  `runner_status.pause` (`null` when not paused), and those items' `wait` is `{"resource": {"kind": "queue_paused",
  "reason", "until"}}`. The pause also has `except` and `paused_runs`, the runs `--in-flight`
  paused. `queue status` prints an except-mode pause as `Queue paused except for <tickets> since
  ...`. The API server's `queue_changed` event fires on a pause and a resume.
- **`in_flight`.** The status JSON's `in_flight` is true while an item is `running` or
  `merging`, its ticket check is running, or an `approved` one can still merge (its merge isn't
  held with `queue hold --after`, and the queue isn't paused or its pause lets merges finish).
  A `gated` item doesn't count: it waits for a person. Nor does an item whose run is paused: it
  is idle until its run is resumed. A script waits for
  `in_flight` to be false to know a paused queue has drained; `scripts/release/finish.sh` does
  before installing a release, unless it is given `--in-flight`.
- **`queue wait`.** The items the pause holds aren't left to run, so a paused queue with nothing
  in flight returns `nothing_to_run` (0), listing them with the cause `paused` and `next:
  conductor queue resume`.
- **The install pause** (#4454). When a person approves the gate of conductor's own `release`
  run (the repo whose GitHub remote is conductor's) for a version newer than the runner, the
  runner pauses the queue: no item starts in any repo, the items under way finish, and approved
  ones merge (`--let-merges-finish`). Its reason is `installing conductor <version>`, it has no
  `until`, and `queue status` adds `Paused until conductor <version> is installed: run
  scripts/release/finish.sh <version>, then conductor queue run`. The JSON's pause has
  `until_conductor` (`null` for any other pause); no pause has both `until` and
  `until_conductor`. A runner of that version or a later one ends it, and an older one doesn't;
  it ends too when the release's run fails, is cancelled or stopped after the approval, or with
  `conductor queue resume`, and it doesn't come back for the same approval. A pause in force
  before the approval is neither replaced nor ended, and a release of another repo pauses nothing.
  It is recorded in the queue's actions as a person's. `finish.sh` finds the queue paused and
  keeps the pause, and the runner of the new build ends it: the one `finish.sh` starts again
  when it stopped one, or else `conductor queue run`.
- **MCP and web.** `conductor_queue_pause` (`reason`, `for`, `let_merges_finish`, `in_flight`,
  `except`) and `conductor_queue_resume`; `PUT` and `DELETE /api/queue/pause`
  ([body](user-guides/getting-started-web.md#changing-the-queue)).

| | `queue pause` | `queue stop` |
|---|---|---|
| The runner | keeps running | exits at its next poll |
| Runs in flight | keep going, and their end is recorded; with `--in-flight` they pause at their next step | keep going; nothing records their end until `queue run` |
| Approved items | wait, or merge with `--let-merges-finish` | wait for a runner |
| New ticket runs and checks | none | none |
| Ends with | `queue resume`, or `--for` running out | `queue run`, or the next login with the runner's launchd agent installed |
| Stored | yes; outlasts a runner restart and a reboot | as a request to the live runner only |

The pause holds the queue, not its runs: a run in flight goes on to its end, unless `--in-flight`
pauses it.

## Pausing a run

`conductor workflow pause <run> [--reason <text>]` pauses a run at its next step (#3911). So do
`conductor_pause_run` and `POST /api/workflows/runs/{id}/pause`.

- **The step that runs finishes first.** Then the run waits, paused, and its engine process ends.
  The answer names that step. An agent step can take a while.
- **A run with no step running pauses at once:** one that waits at a gate, for a pool place or for
  a usage reset. The answer names the step it goes on with.
- **The whole tree pauses.** The pause is kept on the root run, so pausing a child run pauses its
  root. A second pause keeps the first, with its `by`, reason and time.
- **A gate of a paused run can still be answered.** The answer counts after the resume.
- **Resuming.** `conductor workflow resume <run>` goes on from the next step, on the conductor
  installed then. Before the pause took effect, it takes the pause back and the run goes on. A
  queue item's paused run is resumed by the queue runner where it paused; the resume takes no
  step, model, `--restart` or `--force`.
- **Refused** for a run that ended or is being cancelled. Nothing changes.

A paused run is not a failure and asks nobody for anything:

- **Waits.** `conductor workflow wait` keeps waiting through a pause, with the same exit codes.
  Its answer and `queue status` show the run as paused, with who paused it, why, since when and the
  step it goes on with. The item's `wait` is `{"resource": {"kind": "paused", "by", "reason",
  "since", "step"}}`. It isn't in "needs you", and `queue wait` gives the item the cause
  `run_paused`, not a failure.
- **It is idle.** A paused item holds no pool place and doesn't count as in flight: it doesn't make
  `in_flight` in `queue status --json` true. So `scripts/release/finish.sh` and the release run don't
  wait for it. The release run's `check-release-ready` still counts an unmerged item on the release
  branch.

## Changing a pool's size live

A pool is a number of places that runs and items take turns in: `agent` (the agent steps of ticket
runs), `check` (ticket checks: its size is how many run at once), one `merge:<repo>/<base>` for each repo and base, `compute` (builds
and test suites, [below](#the-compute-pool)), `external` (steps that wait on GitHub's CI or another
outside source, with no limit, [below](#the-external-pool)) and the pools of the repos' own steps
([How it is built](#how-it-is-built)). Their sizes come from the config. They can also be changed
while the runner goes on (#4038):

```bash
conductor queue pool list                      # every pool: its size, who has a place, who waits
conductor queue pool set agent 2 --for 1h      # two agent steps at once, for an hour
conductor queue pool set 'merge:*' 0           # start no merge, in any repo
conductor queue pool set compute 3             # three builds or test suites at once
conductor queue pool set check 3               # three ticket checks at once
conductor queue pool reset agent               # back to the config's size
```

- **When it applies.** A higher size lets the next ones start at the runner's next poll. Lowering a
  size stops no step that runs, so `list` can show more holders than places for a while. Between two
  steps a run asks for its place again: when the pool has more holders than places, the run gives its
  place back and waits. **0** holds the pool: nobody starts another step there. (Only in the config
  does 0 count as 1.)
- **To free a place now,** cancel the run that holds it: a running script step is stopped, and its
  place is free [within the grace period](#a-pool-for-a-repos-own-step).
- **How long it lasts.** Until `pool reset`, or until `--for` (`30m`, `2h`, `1d`, at most 30 days)
  runs out. It is stored, so it outlasts `queue stop` + `queue run`, holds with no runner running,
  and wins over the config meanwhile.
- **What a reset goes back to** is the size the runner last recorded, which it does when it starts. A
  changed `max_concurrent` or `[queue.pools]` still needs `queue stop` and `queue run`.
- **Patterns.** The merge lanes have their size from the pattern `merge:*`. Setting the pattern
  changes every lane without a size of its own. Setting `merge:alpha/main` gives that lane its own,
  until it is reset. `list` says which pattern a size comes from. Quote a pattern in the shell.
- **`external` has no size.** It has no limit, so `set` and `reset` refuse it.
- **The pools have to be known.** The first start of the runner records them, `compute` included.
  Before that, and for a misspelled name, `set` and `reset` are refused, with the names there are,
  and `list` shows no pools.
- **Claude usage.** More agent steps at once use up the 5-hour window faster. So `pool set agent`
  also prints the reading of `conductor usage`, and the MCP tool returns the latest stored one as
  `usage`. Nothing is refused for it. Each ticket run still goes through the
  [usage admission check](#admission-holds).
- **Names.** Holders and waiters are shown by their ticket (`alpha#41`), a run with its workflow
  (`alpha#41 (ticket-to-pr)`), and a run without a ticket by its workflow and repo. A command run with
  [`queue pool run`](#a-pool-place-around-a-command) is shown by itself; its `holder` has the kind
  `process`, and the entry has a `command` that says which run and step it belongs to (#4808).
- **Where a live size shows.** `queue status` prints a line for each, such as ``Pool agent: 2 places,
  set live until <time>; config: 1 (`conductor queue pool reset agent`)``. The JSON (`--json`,
  `conductor_queue_status`) has them in `runner.pools_set_live`, and `GET /api/queue` in
  `runner_status.pools_set_live` (`pool`, `capacity`, `default_capacity`, `until`), empty when there
  are none.
- **`capacity` can be `null`** in the pool list, for a pool with `unlimited` or `external` set. No pool
  is either yet.
- **MCP and web.** `conductor_queue_pool_list`, `conductor_queue_pool_set` and
  `conductor_queue_pool_reset`; `GET /api/pools`, `GET /api/pools/{pool}`, and `PUT` and `DELETE
  /api/pools/{pool}/capacity`, with the event `pools_changed` (see the
  [web guide](user-guides/getting-started-web.md#the-pools)). The list has the same JSON everywhere.
  The routes name a pool by its `id`, in which a `/` is `~2F`; the commands and tools take its `key`.

## Which workflows use which pool

A run takes its places in the pool that its workflow is assigned to (#4086). Without any change the
queue's runs use the pools in the table [below](#how-it-is-built), and a run started outside the
queue, by a person or a session, uses none.

```bash
conductor queue pool assign review-pr agent                  # your own reviews take turns with the queue's agents
conductor queue pool assign review-pr reviews --capacity 2   # or get a new pool with two places
conductor queue pool assign '*' agent --repo alpha --for 2h  # every other run you start in alpha, for two hours
conductor queue pool assign ticket-to-pr big --runs queue --capacity 1
conductor queue pool unassign review-pr                      # back to the config's or the built-in pool
conductor queue pool list                                    # each pool with the workflows that use it
```

- **Which runs.** `--runs outside`, the default of `assign`, is for the runs started outside the queue,
  `--runs queue` for those the queue starts, and `--runs all` for both. `unassign` removes both unless
  `--runs` says otherwise.
- **Which assignment counts.** The most specific one: the workflow in the run's repo, the workflow, `*`
  in the repo, `*`. Of two that are equally specific, the one set live wins over the config's, and that
  over the built-in one. `assign` lists the more specific ones that it doesn't change, with the command
  for each.
- **A run keeps its pool.** It has the pool that was assigned when it started until its end, also when
  it is resumed or retried from a step. Its child runs use the same one. A change counts for runs that
  start later.
- **How long it lasts.** Until `pool unassign`, or until `--for` is over. Then the config's or the
  built-in assignment counts again, not an earlier live one.
- **`none`** means no pool, and only runs started outside the queue can have it. To let the queue run
  more at once, raise a pool's size.
- **A new pool** needs `--capacity`. It keeps that size until `pool set` changes it. With an existing
  pool, `--capacity` is `pool set`, with the same `--for`.
- **In the config**, `[[queue.pool_assignments]]` has the same choices ([Config](#config)).
- **Agent steps only.** An assignment covers the agent steps of a run. A queued item's merge run has its
  place from start to end, whatever its pool. The script steps take the pool that the workflow file's
  `resource`, the repo's `[step_pools]` or the built-in [`compute`](#the-compute-pool) and
  [`external`](#the-external-pool) steps give them, in a run started outside the queue as in a queued
  one (#4416), with an assignment or without. Only `none` takes that away: a run assigned to `none`
  takes no place for its script steps either.
- **Merges need a pool with one place.** The built-in `merge:{repo}/{base}` is one pool per repo and base
  branch. In a pool with more places two PRs can merge into the same base at the same time, untested
  together. `assign` warns about that. Only `--runs queue` can use `{repo}` and `{base}`.
- **MCP and web.** `conductor_queue_pool_assign` and `conductor_queue_pool_unassign`; `GET`, `PUT` and
  `DELETE /api/pool-assignments` (see the [web guide](user-guides/getting-started-web.md#the-pools)).
  `pool list --json` and `conductor_queue_pool_list` have the list in `assignments`, beside `pools`.

### Runs outside the queue in a pool

A run started outside the queue takes a place before each step that has a pool and gives it back after
it, as a ticket run does:

- **Its script steps** take the place the same step of a queued run takes: the workflow file's
  `resource`, then the repo's `[step_pools]`, then the built-in [`compute`](#the-compute-pool) and
  [`external`](#the-external-pool) steps (#4416). No setting turns it on. A command in such a step
  that runs with `conductor queue pool run` for the pool the step holds runs under the step's place.
- **Its agent steps** take a place only when the workflow has a pool assigned. Without one they take
  none.
- **Assigned to `none`,** it takes no place at all, for its agent steps or its script steps.
- **A run created before 0.45.1** keeps what it did then, also when it is resumed: its script steps
  take no place.

When the pool is full:

- **`conductor workflow run` says so at once,** on stderr, with who has the places.
  `conductor_run_workflow` says it in its reply.
- **The run waits ahead of every queued item,** because a person waits for it. Several go in the order in
  which they started to wait. It takes no place away from a step that is under way.
- **It is suspended** and goes on by itself. A foreground `workflow run` follows it until its end; Ctrl-C
  then stops only the watching.
- **The queue needn't run.** The queue's runner gives these runs their places, also while the queue is
  paused. When no runner is live, conductor starts a small process for them (`conductor queue
  serve-outside`, log in `~/.conductor/logs/serve-outside.log`). It starts, checks and merges nothing
  queued, and ends when no such run waits or when a queue runner is live. `queue status` shows it, and
  the JSON has it in `runner.outside_runner`.
- **A run on a PR without a worktree** (`workflow run --pr` in a temporary checkout) can't be suspended.
  It waits in its own process. Cancelling it takes it out of line at once. When its process is killed, it
  leaves the line once its lease has run out, within about a minute.

## Every running step's pool

A view drawn by pool, one card per pool with who has a place at which step and who waits, can
account for every running ticket (#4189):

- **`pool` on each active step.** The run views list each running or waiting step with the pool it
  is in: `GET /api/workflows/runs` and `GET /api/workflows/runs/{id}` in `active_steps`,
  `conductor workflow active --json` in each run's `active_steps`, and `conductor_get_run` and
  `conductor_list_runs` as `pool: <name>` lines. It is `null` (`none` in text) for a step in no pool.
- **How it is found.** The place the step's run holds or waits for; else a place an ancestor run
  holds for its `call workflow` or `foreach` step; else the place the run tree works under, such as
  a merge run's `merge:<repo>/<base>` or a ready check's `check`; else none.
- **`unpooled`.** `GET /api/pools`, `conductor queue pool list --json` and
  `conductor_queue_pool_list` list the running steps in no pool beside `pools`, oldest first, each
  with `repo`, `ticket` (`null` without one), `workflow` (the root run's), `run_id` (the step's own
  run), `step` and `since`. `queue pool list` prints them last, under `Unpooled (running, no pool)`.
  Runs started outside the queue are in it too, unless they hold a place. When the pools or the
  steps can't be read, the request fails (`GET /api/pools` answers 500) and the run views show the
  step's pool as `unknown` (MCP) or fail: `none` is only ever a step that is in no pool.
- **`pools_changed`** also comes when a step in no pool starts or ends.
- **Waits that aren't for a place** keep their own wait reasons: a step at a gate, a run held for the
  usage limit or for a merge ahead isn't running, so it is in neither list. A run suspended for a
  place is a waiter in that pool.
- **A merge run is in two pools** while one of its steps holds a place of its own: the item holds
  `merge:<repo>/<base>` for the whole merge, and its `merged-base-suites` step
  holds the pool that the repo's `[step_pools]` gives it, say `compute`. The pool
  list shows the item under the merge pool and the step's run under `compute`; the step's `pool`
  says `compute`. A client chooses how to show that.

## Waiting for the queue

`conductor queue wait [--repo <slug>]... [--timeout <secs>] [--exit-on <events>] [--ignore <ticket>]... [--since <cursor>] [--cost-cap <usd>] [--json]` blocks until something
happens that a person or session should know about. It makes no `gh` calls and doesn't change the
items; the things it writes are which [slow and stalled steps](#slow-and-stalled-steps) and which
[stuck signs](#stuck-signs) it has reported, the reset time of the last usage hold and the start of the last disk space hold it reported, and the set of issues of each ready release it reported. Unless `--ignore` or `--since` leaves some out, it returns `gate_waiting`, `parked` or `script_waiting` for exactly the
items whose `needs_person` is true in `queue status --json`, so an answered gate never makes it
return.

| Exit | `outcome` | Returned when |
|---|---|---|
| 0 | `nothing_to_run` | no item is left to run (the `queue.empty` condition, also an empty queue) and none needs a person. Items held by the queue pause don't count as left to run (see [Pause and resume](#pause-and-resume)) |
| 2 | `timeout` | `--timeout` seconds passed |
| 3 | `stalled` | a step is past its usual time and makes no progress: an agent, or a script whose reported progress stands still (see [Slow and stalled steps](#slow-and-stalled-steps)) |
| 4 | `gate_waiting` | an item's run or merge waits at a gate for a person. Gates conductor decides itself (`pr_checks`, `quality_gate`) and gates already answered don't count. A sign-off asked at the merge's gate returns this too, not `parked` (#3846) |
| 5 | `parked` | an item failed, shows as `sign-off` or is already fixed and waits for a person to confirm it. One that only waits behind it doesn't count |
| 6 | `runner_gone` | items are left to run, but no runner is running |
| 7 | `slow` | a step takes longer than usual for its repo |
| 8 | `over_cost` | with `--cost-cap`, a `running`, `gated`, `preparing` or `merging` item has cost more than the cap (#3998) |
| 9 | `usage_hold` | the runner holds new starts until the usage window resets; nothing needs doing (#3998) |
| 10 | `disk_hold` | the runner starts nothing new until there is free disk space ([Disk space holds](#disk-space-holds), #4449); runs in flight go on, and nothing needs doing if space frees itself |
| 11 | `branch_suites_failed` | the device suites failed twice on a base branch, so the queue merges nothing more into it ([Device suites on the base branch](#device-suites-on-the-base-branch), #4491) |
| 12 | `stuck` | an agent step shows a sign of being stuck, such as no change to its worktree in `[agents] stuck_no_change_turns` turns ([Stuck signs](#stuck-signs), #4090); it only warns, and the agent goes on |
| 13 | `release_ready` | every issue of a release the queue watches is closed and the release hasn't shipped, by the runner's record of it (#4748); a person starts the release |
| 14 | `script_waiting` | a script step of an item's run says that it waits for a person (`event wait person`, [script events](workflow/language.md#script), #4616): tell the owner its message. Nothing answers it in conductor, and the step must not be started again for it: the script goes on once the person has done it |

Codes 0, 2 and 4 mean what they do for `conductor workflow wait`. Its 3 is also "stalled", but there
the run's engine died, and here the engine is alive and a step makes no progress. Any other code is an error,
such as an unknown repo.

- **Order.** When several apply, a gate goes first, then a failed item or a sign-off, then a script
  that waits for a person, then nothing to run, then an item over the cost cap, then a stalled step, then a slow one, then a stuck sign,
  then a usage hold,
  then a held base branch, then a disk space hold, then the runner, then a release ready to ship,
  then the timeout. `items` lists all of
  the first four either way, each with its own `cause`, and the stalled items before the slow ones.
  A ready release comes after nothing to run too: with nothing left to run the wait still returns
  0, with the ready release in `releases`.
- **`--json`** prints `outcome`, `waited_secs`, `repos`, `remaining` (how many items are left to
  run), the `runner` object of `queue status`, `items`, `nothing_to_ignore` (see `--ignore`),
  `cost_cap` (the `--cost-cap` given, else `null`), `usage_hold` (`resets_at` and the runner's
  `message` for `usage_hold`, else `null`) and `disk_hold` (`path`, `free_gb`, `free_bytes`,
  `min_free_gb` and `since` for `disk_hold`, else `null`), `branch_suites` (the held bases, as
  in `queue status --json`, else empty), `releases` (the releases of its repos that are ready to
  ship and haven't shipped, for every outcome, each as in `runner.releases` of `queue status
  --json`, else empty) and `cursor` (what this result reported, for `--since`).
  Each item has `ignored`, `seen` (see `--since`), `cause` (`gate`,
  `parked`, `not_ready`, `dependency`, `left_to_run`, `paused`, `run_paused`, `stalled`, `slow`,
  `stuck`, `over_cost` or `script_wait`), `cost_usd` (for `over_cost`, else `null`), `state`, `parked_reason`, `parked_from`, `sign_off`,
  `waiting_gate` (with the `step_id` an answer has to name), `retry` (see
  [Failures and retry](#failures-and-retry)), `run_id`, the run to look at or answer, and
  `run_status`, as in `queue status`. For `stalled` and `slow`, `delayed_step` describes the step.
  For `stuck`, `stuck_sign` has the sign, the step and what was seen; other items have no
  `stuck_sign`. For `script_wait`, `script_wait` has the step's `step_id`, `run_id`, `step_name`,
  the script's `message` and `since_at`, and `run_id` is the step's run; other items have no
  `script_wait`.
  The cause `parked` covers a failure, a sign-off and an already-fixed item. The text says
  `already fixed:` instead of `failed:` for the last. A ticket its check held (`not_ready`) has
  `check`, with the check's `questions`, and a gate's `waiting_gate` has its `run_id`, `step_id`,
  `step_name` and `prompt`, so a watcher can act without calling `queue status` too.
- **`--exit-on <events>`** ends the wait only on the events named, comma-separated or repeated
  (#4174): `gate` (4), `parked` (5, which also covers `not_ready`), `stalled` (3), `slow` (7),
  `done` (0, `nothing_to_run`), `runner-gone` (6), `over-cost` (8), `usage-hold` (9),
  `disk-hold` (10), `branch-suites-failed` (11), `stuck` (12), `release-ready` (13) and
  `script-wait` (14). The
  default is all of them, and a timeout
  always ends the wait. For example `--exit-on gate,parked,stalled,done` waits through a slow step
  and returns 4 or 5 as before. The order above holds among the events left: with `gate` left out, a
  gated item isn't listed and a failure returns `parked`. A step whose event is left out isn't
  counted as reported, so its report stays for the next watcher that asks for it, and the same
  goes for a usage hold when `usage-hold` is left out, a disk space hold when `disk-hold` is, and
  a ready release when `release-ready` is. With `script-wait` left out, an item whose script
  waits for a person is at work as any running item: its steps and its cost count.
  Leaving out
  `stalled` hides a stalled step altogether: it isn't reported as slow instead. Leaving out `done`
  with no `--timeout` waits forever once the queue is empty.
- **`--ignore <ticket>`** (#4302, repeat for more tickets) is for an item that waits for its owner
  while the rest of the queue goes on. It takes the ticket forms `queue retry` takes.
  - It ignores what the item needs a person for when the wait starts, not the item: its open gate
    (by `step_id`), its failure, sign-off or already-fixed finding, its ready-check hold, or the
    wait of a script of its run (by its step and the time it began). That
    alone doesn't end the wait. Another gate ends it, also one that opens beside the ignored one,
    and so does a failure after the item ran again, or a hold by a later check. Moving the item or
    marking it with `queue fixing` doesn't make its failure a new one.
  - Every outcome, a timeout included, lists the ignored items that still wait after its own items,
    with their usual `cause` and `ignored: true`. The text puts them under `ignored, still waiting
    for a person:`.
  - They don't count in `remaining` or for `runner_gone`: when nothing else is left to run, the wait
    returns `nothing_to_run`. Tickets that are `pending` behind an ignored item at a gate are left
    to run as usual, so the wait goes on for them.
  - An item that needed nobody when the wait started is accepted, and named in
    `nothing_to_ignore` (the owner may have answered in the meantime). Nothing is ignored for it.
  - So is a ticket conductor knows (it is in the synced tickets) that has no queue item any more,
    for example after `queue remove` or a merge outside the queue (#4510), named as `<repo>#<n>`
    or by its ticket ULID. A session that restarts its wait with the same list goes on.
  - A slow or stalled step of an ignored item still ends the wait.
  - A ticket conductor doesn't know, a bare number that matches no queue item, or a ticket outside
    the repos of `--repo` is an error.
  - Nothing is stored. The item keeps `needs_person` and stays in every client's list, and other
    waits still return for it.
- **`--since <cursor>`** (#4517) is for a session that goes on watching after it reported what a
  wait returned. Every result has a `cursor`, a short text that the caller passes back unread to
  the next wait.
  - What that result reported doesn't end the wait while it stays the same: a gate by its
    `step_id`, a failure, sign-off or already-fixed finding by its attempt (as `--ignore` tells
    them apart: the same reason and runs, and the run didn't end again), a ready-check hold by its
    check, an item over the cost cap by its runs and the cap, a held base branch by its hold, and
    a script's wait for a person by its step and the time it began.
    Another gate of the same item, a failure after the item ran again, a hold by a later check, a
    retried item still over the cap, another cap, a base held again, or a script's new message
    end it.
  - The cursor says what was reported when that wait returned, not what is there when the next one
    starts, so anything that happened between the two waits ends the new one at once. Nothing is
    missed while the session reports.
  - Every outcome, a timeout included, lists the seen items that still wait after the new ones and
    before the ignored ones, with their usual `cause` and `seen: true`. The text puts them under
    `seen, still waiting for a person:`. A held base branch that was seen isn't listed again.
  - Like ignored items, they don't count in `remaining` or for `runner_gone`: when nothing else is
    left to run, the wait returns `nothing_to_run`.
  - Slow and stalled steps, a usage hold and a disk space hold aren't in the cursor. Each is
    reported once by its own record, whoever waits, so a stalled step's repeat report still ends a
    wait given `--since`.
  - The cursor holds everything it needs: nothing is stored for it, and without `--since` the
    wait works as before. A cursor that can't be read is an error that says to start without
    `--since`.
  - `--since` and `--ignore` work together. Only `--ignore` gives an item to its owner (see
    [What a person is told of](#what-a-person-is-told-of)): a seen item stays in the hands of the
    agent that waits.
- **`--cost-cap <usd>`** (#3998) returns `over_cost` (8) when a `running`, `gated`, `preparing` or
  `merging` item has cost more than that many US dollars: its ticket run, `prepare-merge` run and
  merge run, each with its child runs, the sum `conductor workflow run-stats` reports (the item's
  `cost_usd` in `queue status`). `items` lists every such item with its `cost_usd`, and `run_id`
  is its live run. The wait only reports: it stops and parks nothing, which is the session's or a
  person's call. Nothing is recorded either, so as with a failed item the next wait returns at
  once again, until the item is retried, removed or the cap is raised. An item whose run is
  paused isn't checked, and an ignored item's cost still counts. Without `--cost-cap` no cost is
  read and nothing changes. A negative or non-numeric cap is refused.
- **A usage hold** (#3998): while the runner holds new starts for the usage window
  (`runner.admission_hold_until` is in the future and the runner is running), the wait returns
  `usage_hold` (9) with `usage_hold.resets_at`. Nothing needs doing: it says why the queue is
  quiet. Each reset time is reported once, whoever waits: the wait stores the reset time it
  reported in the database, and a hold with that reset time doesn't end the next wait. A hold
  with a new reset time is reported again. A wait that returns anything else, or leaves
  `usage-hold` out of `--exit-on`, reports nothing of it.
- **A disk space hold** (#4449): while the runner starts nothing new for a nearly full disk
  (`runner.disk_hold` is set and the runner is running), the wait returns `disk_hold` (10) with
  `disk_hold.path`, the folder whose file system is short, and `disk_hold.free_gb`. Runs in flight
  go on, and nothing needs doing if space frees itself; otherwise a person makes room. Each hold
  is reported once, whoever waits, by the time it began (`disk_hold.since`), which the wait stores
  as it does a usage hold's reset time. A later hold is reported again.
- **A held base branch** (#4491): while the device suites of `[queue.branch_suites]` have failed
  twice on a base, the wait returns `branch_suites_failed` (11), with the commit, the failing
  tests and the PRs merged since the last good commit. Like a failed item, it makes every wait
  return at once until a person lifts the hold with `queue branch-suites --run` or `--accept`.
- **A release ready to ship** (#4748): every issue of a release the queue watches is closed
  (without a milestone, every item of its branch merged or was closed) and the release hasn't
  shipped. The wait returns `release_ready` (13), with the release in `releases`: its `repo`,
  `version`, `state`, `open_issues`, `not_queued` and the `waiting` tickets, those queued with
  `--after-release` for it. It reads the runner's own record, the one behind `runner.releases[].ready`
  of `queue status`, and asks GitHub nothing. Each release is reported once per set of issues,
  whoever waits, as `queue.release_ready` is announced: the wait stores the release's ready key in
  the database (`_conductor_meta`, key `queue_wait_release_ready:<repo>:<version>`), and an issue
  added and closed later reports it again. A wait that returns anything else, or leaves
  `release-ready` out of `--exit-on`, reports nothing of it. It comes after every other event and
  after `nothing_to_run`: a script that waits for an empty queue still gets 0, and that result
  lists the ready release in `releases`. With `--repo`, only releases of those repos count. The
  text says `my-repo 1.4.0 is ready to release: all its issues are closed. 2 tickets wait for
  it.`, and names `Start the release: conductor worktree create … then conductor workflow run
  release …` when the repo's checkout or its cached pipeline base has a `release` workflow. A
  person starts the release. The runner stops watching a release that nothing waits for once it
  announced it ([Which releases are watched](#waiting-for-a-release-to-ship)), so a wait started
  a minute or more after that no longer lists it; `queue.release_ready` covers that case.
- **`--repo`** counts only that repo's items, for every condition, and can be given more than
  once. The runner is machine-wide, so it is reported as gone only when one of those repos has
  items left. An item waiting behind another repo's failed item isn't left to run: the wait returns 0 and
  lists it with cause `dependency`. `--repo` only filters who is told: it doesn't stop a session
  from answering another repo's gate.
- **An item left failed or unsigned makes the next wait return at once**, and so does an unanswered gate.
  Retry, approve or remove the item, or answer the gate, before waiting again. Retrying it with
  `--after`, or marking it as being fixed, also stops it from making the wait return. When it stays
  with its owner, pass `--ignore`: a `queue fixing` mark would say that nobody is needed. A
  session that has already reported it passes the last result's `cursor` as `--since` instead.
- **A settling item counts as left to run** (a ticket edited while its ready check ran; see
  [Checking tickets before they start](#checking-tickets-before-they-start)). It needs no person,
  so the wait doesn't return `parked` for it, nor `nothing_to_run`: the runner checks it again
  once its edits settle, and the wait returns `parked` (5, cause `not_ready`) only if that re-check
  holds the ticket as not ready. It counts for `runner_gone`, listed as `left_to_run`, since only
  the runner re-checks it; while the queue is paused it is held, as a pending item is. `--exit-on`
  has no value for it: settling is never a reason to end a wait.
- **An item being fixed counts as left to run**, so the wait doesn't return `nothing_to_run`
  while the fix is under way; when its mark runs out it is failed and the wait returns `parked`.
  This is the rule `needs_person` follows in `queue status`: an item marked with `queue fixing`
  needs no person while its mark lasts, whatever `--exit-on` says.
  It doesn't count for `runner_gone`: the runner has nothing to do for it. Each item in `--json`
  also has `waiting_after` and `being_fixed`, as in `queue status`.
- **Only the runner records what a run did.** The outcomes follow the stored states, so with the
  runner stopped an item whose run ended is still left to run, and the wait returns
  `runner_gone` (6). Its `run_status` in `--json` shows the run ended, and the text lists those
  items under `runs ended, waiting for the runner to record them:` before `next: conductor queue
  run`. A `left to run:` line adds the same note, for example `left to run: alpha#7 (running;
  run completed; the runner will update it)`.
- **A runner whose process is alive but whose heartbeat is old** is reported after another minute
  of awake time, because every heartbeat looks old right after the machine wakes from sleep.

The MCP tool `conductor_queue_wait` (`repo`, `timeout_secs`, `exit_on`, `ignore`, `since`, `cost_cap`) returns the same JSON, `cursor` included.
The plugin's `/conductor-queue-watch` skill is the loop a Claude session runs around it: one wait in
the background, the action for each outcome and cause, a short report, then the next wait.
`exit_on` takes the events `--exit-on` does, as an array or comma-separated, and an unknown name
is an error. `ignore` takes the tickets `--ignore` does, in the same two forms, and answers the
same way. `since` takes the `cursor` of an earlier result, as `--since` does; an empty one counts as
none. `cost_cap` is a
number of US dollars (or a string of one), as `--cost-cap` takes. Its timeout
default and caps are those of `conductor_wait_run`; a `note` says when a cap applied.

### Slow and stalled steps

A run can be alive and still get nowhere: an agent that hangs, or a script that waits for something
that never comes. So each running step is compared with how long it usually takes (#4003).

- **Its limit** is the 95th percentile (p95) of the step's recent runs, times `stall_margin`, and
  never below `stall_floor_minutes`. Its recent runs are those of the same step in the same workflow
  and repo, from the last `stall_window_days`, at most the last `stall_max_samples`. Each retry and
  loop round counts on its own. Failed, stopped, dry and resumed runs, and runs that hit a usage
  limit, are left out.
- **With little history,** under `stall_min_samples` runs in the repo, the step's runs in all repos
  count. With too few there too, the limit is `stall_default_minutes`.
- **`slow`** is a step past its limit. **`stalled`** is one past its limit that has also made no
  progress for `stall_floor_minutes`. For an agent that is no event, and nothing written to its log.
  A script is judged by the progress it [reports](workflow/language.md#script) and the wait it
  says it is in (#4123, #4616):

  | The script step | Past its limit it is | Its progress counts from |
  |---|---|---|
  | has reported no progress in this attempt, and says no wait | `slow` | (it may just be quiet) |
  | has reported progress, and says no wait | `stalled` once its progress has stood still for `stall_floor_minutes`, even while it prints; else `slow` | the last change of its progress (an old conductor's row: its last output) |
  | says it waits for a person (`event wait person`) | neither: the run or item asks a person instead | |
  | says it waits quietly, before its `--until`, or with none | `slow` | |
  | says it waits quietly, past its `--until` | as a script that says no wait | the `--until`, or a later change |

  The same progress reported again doesn't count as a change, so a script that prints "still
  running" while its count stands still becomes `stalled`.
- **Waiting doesn't count.** Time spent waiting for a place in a pool, an outside source, a usage
  limit or a person is in neither the step's time nor its history, and a step that waits for a person
  isn't reported. So a script that holds a place in [the external pool](#the-external-pool) isn't
  reported as stalled for that time, however quiet it is.
- **One hang gives one report.** A `call workflow` step isn't checked itself, only the steps of the
  child run, and the report names the inner step and its run.
- **The machine's sleep** is never taken for a stall. It does count in a step's time so far, so a
  step can be `slow` after the machine slept through it.

`queue wait` returns for a `slow` step once, and for a `stalled` one again every
`stall_repeat_minutes` while it lasts, or when the step made progress and then stalled again. What was
reported is stored, so all watchers, CLI and MCP, share it, and two of them don't report the same
thing. An item with several such steps is listed with the worst one; the next wait returns the next.
A gate, a failure or an empty queue goes first and uses up no report.

The wait only reports: the run goes on, and stopping or resuming it is up to you. Every report says
which limit applied and why:

```text
slow: my-repo#41 (running): implement 41 min, limit 36.4 min (p95 18.2 × 2 from 46 my-repo runs)
  run: 01KKFYDVE7F0X5KPR9Q7CX6SJ3
  step ID: 01KKFYE0B2M7T4W8ZC5N9HQJRD
  next: conductor workflow step-log 01KKFYDVE7F0X5KPR9Q7CX6SJ3 implement
```

`queue status` shows the delay of each item in the WAITS ON column, reported or not, and in the
JSON and `GET /api/queue` as `delayed_step`: `level`, `run_id`, `workflow`, `step_id`, `step_name`,
`started_at`, `elapsed_secs`, `limit_secs`, `limit_source` (`repo`, `all_repos` or `default`),
`p95_secs`, `samples`, `last_change_at`, `last_change_secs` and `description`. The two `last_change_*`
fields are `null` for a script that reported no progress. The item's `state` and `needs_person` don't
change.

### Stuck signs

The turns an agent takes say little about whether it gets anywhere, and an agent going round in
circles is neither slow at first nor silent. So while an agent step runs, conductor also watches
what it does for a sign that it is stuck (#4090). Of the four signs looked at, only one told good
steps from bad ones in the logs of past steps, so only it is used
([the report](perf/stuck-signs-report.md)):

- **`no_change`**: a step whose agent has `can_commit: true` (one meant to change files; planning,
  reading and reviewing steps never get it) took `[agents] stuck_no_change_turns` turns (default 20)
  and its worktree stayed the same. Turns are the agent's own messages; a helper's don't count, but
  what a helper changes does. The worktree's state is a git tree of it, untracked files included,
  read every 5 turns and after an edit, never through the real index. The count starts at the
  step's start, so a long read first counts too. `stuck_no_change_turns = 0` turns it off.

A sign only warns, once per step and sign: the agent goes on, and nothing is stopped. An attempt
that goes on after a stop at its turn limit is the same step, so it doesn't warn again. Each sign is
sent as an `agent_run.stuck_sign` notification ([Notification hooks](notification-hooks.md)), and
`queue wait` returns it once as `stuck` (12), after a stalled or slow step:

```text
stuck: my-repo#41 (running): implement: no change to the worktree in 20 turns (turns 31–50)
  run: 01KKFYDVE7F0X5KPR9Q7CX6SJ3
  step ID: 01KKFYE0B2M7T4W8ZC5N9HQJRD
  next: conductor workflow step-log 01KKFYDVE7F0X5KPR9Q7CX6SJ3 implement; it goes on, nothing was stopped
```

It shows as a field, not a state: `stuck_signs` on the item in `queue status --json` (and in
its `detail` in `GET /api/queue`: `sign`, `run_id`, `step_name`, `iteration`, `step_id`, `agent_run_id`, `detail`,
`turn` and `seen_at`, left out when there is none), a `Stuck:` line under the item in the text,
`stuck_signs` in `GET /api/workflows/runs/{id}`, a `stuck (no_change):` line under the step in
`conductor workflow show`, and a warning on the step's row in the TUI's run view. When the item is
then parked at its second turn-limit stop in a row (#4089), the reason ends with
`; seen: <what was seen>`.

## How long a milestone took

```bash
conductor queue milestone-report --milestone 0.42.0                 # in the repo's checkout or a worktree of it
conductor queue milestone-report --milestone 0.42.0 --repo alpha --json
```

The first line of the text is a summary. MCP `conductor_queue_milestone_report` (`milestone`,
`repo`) and `GET /api/queue/milestone-report?milestone=X.Y.Z&repo=<slug>` return the JSON that
`--json` prints.

**The old names (#4004).** Before 0.46.0 the command was `conductor queue report`. That name still
works: it takes the same options, prints the same output, and prints one line on stderr naming the
new command. `GET /api/queue/report` still answers as the new route does, and is marked
deprecated in the OpenAPI document. The MCP tool `conductor_queue_report` is gone: use
`conductor_queue_milestone_report`. The report
only reads the database, and works while the milestone is still going. The run times and waits come
from `runkon-stats` (#4250).

**Which runs count.** The milestone's items are those whose base is `release/X.Y.Z` in the repo. Their
runs are the ticket, prepare and merge runs, with all the runs below them:

- A run that a retry replaced counts too, and so do the runs of an item that left the queue. Both
  are found by their worktree, whose recorded base has to be the milestone's.
- The ready checks and the runs a person started don't count.
- A milestone with more than 200 top-level runs, or 2,000 runs in all, is refused. Nothing is cut
  short.

**The fields.** Lengths are in milliseconds and times are RFC 3339. An absent value is `null`.

| Field | What it is |
|---|---|
| `milestone`, `repo` | What was asked for |
| `wall_ms` | From the first ticket queued to the last one merged, or to now while none is merged |
| `running_ms` | The time with any of the runs going. Runs that overlap count once |
| `active_ms` | `running_ms` less the time in which the runs only waited |
| `waits_ms` | The waits by kind: `gate` (a person), `pool` (a pool place), `external` (an outside source, such as CI), `usage` (a usage limit) and `stopped` (from the end of a failed or stopped run until it was resumed) |
| `pool_waits_recorded` | `all`, `some` or `none` of the runs had their pool waits recorded |
| `pool_waits` | Which pools the tickets waited for: `pool`, `waited_ms` and `longest_ms` for each, each ticket's own waits added up (see **Pools** below) |
| `idle` | The stretches with nothing running: `from`, `to`, `label` and `item`, the ticket the label names |
| `tickets` | `ticket`, `queued_at`, `started_at` (its first run), `merged_at` (the end of its merge run), `working_ms` and `pool_waits` (its own, see **Pools** below), in queue order |
| `chain` | The tickets that set the end, first to last |

- **Waits.** A wait in one run doesn't count while a step of another run works. The kinds can overlap:
  a run that failed on a usage limit and was resumed has the same time in `usage` and `stopped`. So
  they needn't add up to `running_ms` less `active_ms`.
- **Not recorded.** Conductor records the waits for a pool place since 0.42.0 (#4286). When any of the
  runs started before the database was upgraded, `waits_ms.pool` is `null` and the text says
  `not recorded`; it is never shown as 0. Those runs' `active_ms` and `working_ms` still contain the
  time they waited for a place.
- **Pools** (`pool_waits`, #4681). `pool` is the pool's key, as in `/api/pools`. On a ticket,
  `waited_ms` is how long its runs, child runs included, waited for that pool: overlapping waits
  count once, time in which a step of the same ticket worked doesn't count, and neither does the
  time the pool was held for a usage limit. `longest_ms` is the longest single wait, less its
  usage-hold time. On the milestone, `waited_ms` is the sum over its tickets and `longest_ms` the
  longest of them, so two tickets that wait at once both count: it can be more than
  `waits_ms.pool`, and than `wall_ms`. The list has the longest `waited_ms` first, then by name, and
  no pool whose waits took none of the ticket's time. It is `[]` when nothing waited, and `null`
  unless the pool waits were recorded for all of the runs: the milestone's (`pool_waits_recorded`
  is `all`), or the ticket's own. Under "Waits" the text shows the milestone's figures, and nothing
  when the list is `[]` or `null`:

  ```
  Pools (each ticket's own waits, added up):
    compute                4h00m, longest 58m00s
    agent                  13m00s, longest 5m00s
  ```
- **A ticket's times.** `queued_at` is `null` for a ticket that left the queue. `merged_at` is `null`
  when the queue didn't merge its PR: it was closed as fixed, merged by a person, or isn't done.
- **The chain** goes back from the ticket merged last. Each step takes, of the tickets that block it
  (GitHub's "blocked by" links), the one merged last before it started, and stops when there is
  none.

**Why nothing ran.** Each idle stretch has the first of these labels that applies:

1. `usage limit`: the runner held the `agent` pool for a usage limit during the stretch. The hold may
   start up to a minute after the stretch did and end up to a minute before it, because the runner
   acts at its polls.
2. `paused: <reason>`, or `paused` for a pause without a reason (#4700): the queue was paused, from
   the `pause` rows of `queue_actions` (see "Who did it" below). A pause ends at a `resume`, at the
   next `pause` (which begins a stretch with its own reason) or at the end its `--for` gave. A pause
   with `--except` that left out a ticket of the milestone doesn't count for it.
3. `waits for release <version>`: every ticket of the milestone that hadn't merged waited for that
   release to ship (`queue add --after-release`). An item's wait begins when it was queued and ends
   at its `after_release.shipped_at`, when the runner saw the release ship. An item removed from the
   queue doesn't count.
4. `after #<ticket> <status> at <step>`: a run ended `failed`, `cancelled` or `stopped` in the minute
   before the stretch. Without a known step, ` at <step>` is left out.
5. `#<ticket> attempt failed: <why>` or `#<ticket> attempt expired`: the start of an item failed, or its
   claim ran out, during the stretch. An item keeps these only until a person moves it on.
6. `unknown`: nothing with a time explains it. The queue keeps an item's state only as it is now, so
   the report can't say that an item was being fixed or waited for another. A pause from before
   #4700 has no row, and a release that shipped before it has no `shipped_at`, so those stay
   `unknown` too.

The first three cover a stretch together: where they overlap the earlier one wins, so `paused` wins
over a release wait (a person can end it). When together they cover the whole stretch, up to a
minute at each end and between two of them, the stretch is split where the cause changes, and each
part has its own label: a pause during a release wait gives `paused`, then `waits for release`. A
stretch they cover only in part is labelled whole by the rules after them.

**`usage limit` doesn't show up yet.** The label reads runkon's log of pool holds, and conductor doesn't
write its usage holds there: it keeps only the current one. Such a stretch gets one of the other
labels until it does.

### Trends over finished milestones

`GET /api/queue/trends?repo=<slug>&limit=<n>` compares a repo's finished milestones (#4383): what
their tickets cost, where each ticket's time went, how long each step took, and which steps fail.
It is read-only, answered from the database, and the report's fields don't change. There is no CLI
command or MCP tool for it, and it judges nothing: the client compares.

- **`repo`** is a slug. Without it, every registered repo that has a finished milestone is listed,
  by slug. A repo that isn't registered is a 404, as in `/api/queue/milestone-report`. A repo asked
  for is listed even without a finished milestone.
- **`limit`** is the most milestones for each repo, 6 by default, from 1 to 50. Another value is a
  400.

**A finished milestone** is a `release/X.Y.Z` base with at least one ticket the queue merged, and no
item that is queued, running, merging or parked (`pending`, `ready`, `running`, `gated`, `approved`,
`preparing`, `prepared`, `merging`, `parked`). A `failed`, `cancelled`, `closed` or `handed_off`
item doesn't hold it back. The milestones are listed by their last merge, newest first.

**For each milestone:**

| Field | What it is |
|---|---|
| `milestone` | The milestone |
| `first_queued_at`, `last_merged_at` | When its first ticket was queued (or started, when that is earlier) and when its last merge ended |
| `wall_ms`, `pool_waits_recorded`, `chain` | As in the report |
| `merged_tickets` | How many of its tickets the queue merged |
| `totals` | Over its merged tickets: `cost_usd`, `parts_ms`, `steps_ms` and `pool_waits`. Totals, not averages: divide by `merged_tickets` |
| `tickets` | Each merged ticket, in queue order: `ticket` (its number), `title`, `url`, `cost_usd`, `run_ids` (its top-level runs), `parts_ms`, `kind` and `pool_waits` |

A ticket's `kind` is `bug`, `feature` or `upkeep` by [the table of kinds](#the-kind-of-a-ticket),
from its labels or Jira issue type as they are now, also for figures that were kept: a label changed
later changes it. It is `null` when nothing in the table fits or the ticket is no longer known.

A ticket's runs are those the report counts for it, so a run that stopped or was replaced counts too,
with its child runs. Its cost is the run-tree cost of each of them. `steps_ms` has, for each step,
the time any of its rows worked, less its own pool waits, summed over the tickets. Gates aren't
steps there: a person's wait is `person`.

**The parts of a ticket's time** (`parts_ms`). Each moment of a ticket counts once, for the first of
these that applies:

1. `agent`: an agent step works.
2. `tests`: a build, test or lint script of the pipeline works.
3. `ci`: a step waits for GitHub's checks, a gate that no person answers (such as `pr_checks`)
   waits, or a recorded `external` wait.
4. `pool`: a recorded wait for a place in a pool. A step's time in its own pool wait, or in its
   run's wait for a place, is `pool`, not the step's part. The part of a pool wait while the pool was
   held for a usage limit isn't.
5. `person`: a gate waits for a person.
6. `other`: any other script step works.

Time with none of these isn't counted, so a ticket's parts can add up to less than the time from its
start to its merge. Usage-limit waits and the time a failed run lay stopped aren't parts: the report
has them (`waits_ms.usage`, `waits_ms.stopped`). A `call workflow`, `foreach` or loop step only holds
other steps, which count instead.

**How the parts differ from the report's waits.** The report counts a wait only while nothing else of
the milestone works, which says what held the milestone up. The parts are worked out for each ticket
on its own, over its own runs. So two tickets that wait for a pool at the same time each count their
wait in full, and the milestone's `totals.parts_ms.pool` is their sum. With several tickets going
side by side, the report can show a few minutes of pool waits where the tickets waited for hours
each.

**Which pools they waited for** (`pool_waits`). A ticket's list is the report's for the same ticket
(see **Pools** in the report), and `totals.pool_waits` adds up those of the merged tickets as
`totals.parts_ms.pool` does: the sum of `waited_ms` and the longest `longest_ms` for each pool. It is
`null` unless `pool_waits_recorded` is `all`. Figures kept before the field was added are worked out
again.

**Which script steps are `tests` and `ci`** is one table, by step name
(`conductor-core/src/queue/trends/steps.rs`). The role decides first: only a script step is classed
by its name, so `verify-acceptance`, an agent step, is `agent`.

| Name | Part | Group in `steps_ms` |
|---|---|---|
| `verify`, `verify-build`, `verify-test`, `verify-lint`, `merged-build` | `tests` | `verify` |
| Any other `verify-*` | `tests` | its own name |
| `precheck-tests` (no longer called, but older runs have it), `analyze-lint` | `tests` | its own name |
| `merged-suites`, `merged-base-suites`, `fixed-suites`, `resolved-suites` | `tests` | `merged-suites` |
| `wait-for-*-checks`, `wait-for-approval-results`, `wait-for-merged-results` | `ci` | its own name |
| Any other script | `other` | its own name |

**Failures** (`failures`, for each repo listed). The steps that failed on their own in the last 30
days, most failures first: for each failed top-level run that ended in that time, the step at the
end of its failure chain, not the `call workflow` steps and runs above it that failed because of it.
Dry runs don't count, and neither does a step that a cancel or a shutdown ended. For each step:
`step`, `count`, `last_at` (when its run ended), `last_error` (the first line of its last error,
without the `Script '…' exited with code N` line) and `occurrences` (`run_id`, `ticket` and `at`,
newest first). At most 500 failed runs are read. Failures are worked out on each request.

**Speed.** A finished milestone's figures don't change, so they are worked out once and kept in
`conductor_milestone_trends` (migration 118). A row is used only while its fingerprint is that of the
milestone now: a hash of its items (state, last change, runs) and of its tickets' top-level runs
(status, end). A new item or run makes it be worked out again. The figures are written during the
request; a failed write is logged, and the answer is the same.

**Refresh.** There is no event of its own: a client asks again on `queue_changed`.

### Tickets filed and closed per week

`GET /api/tickets/flow?repo=<slug>&weeks=<n>` says how fast a repo's GitHub tickets come in and get
finished, how many days of work are open, and how much of it is bugs, features and upkeep (#4632).
It is read-only and answered from the database, which each ticket sync updates. There is no CLI
command or MCP tool for it.

- **`repo`** is a slug. Without it, every registered repo, by slug. A repo that isn't registered is a
  404.
- **`weeks`** is how many finished weeks, 8 by default, from 1 to 52. Another value is a 400. The week
  still going comes before them as one entry more, so `weeks=8` gives up to 9 entries.

**For each repo:** `repo`, `synced_at` (when the last read of its closed issues that succeeded
started), `open` (the tickets open now), `pace` and `weeks`. `open` and each week's `filed`, `done`
and `not_planned` count tickets by kind: `bug`, `feature`, `upkeep` and `none`, which counts those
without a kind.

**Weeks** start on Monday at midnight in the server's time zone, so a week with a change of clocks is
an hour longer or shorter. They come newest first: the week still going, whose `ends_at` is the next
Monday like that of every week, then the finished weeks. A ticket counts in the week of its filed
date (`filed`) and of its closing date (`done` or `not_planned`), by GitHub's dates, never the time
of the sync.

**Pace** covers the last 14 whole days: the 14 calendar days in the server's time zone that end at
the last midnight, so today doesn't count, and a day with a change of clocks is one day like the
others. `filed_per_day` is the tickets filed in those days divided by 14, `closed_per_day` those
closed, done and not planned together, divided by 14. `days_left` is the open tickets divided by
`closed_per_day` before it is rounded, and `null` when nothing was closed. All three are rounded to
one decimal; `days` is always 14.

**Done and not planned.** An issue closed as `not_planned` or `duplicate` is not planned. Anything
else is done: `completed`, and an old issue that GitHub gives no reason for.

**When counting starts.** The ticket sync reads the open issues and, for each GitHub source, the
issues closed since its last read of them: the first time, those of the last 26 weeks. It reads page
by page, with no limit. Counting starts 26 weeks before a repo's first read, and that date is kept
(`ticket_closed_reads`, migration 125) and never moves. A week that begins before it is left out,
never shown as 0, so the answer can have fewer weeks than asked for. When a page fails, nothing of
that read is kept and `synced_at` stays as it was: the next sync reads from the same point again.

**Open again.** An issue that the sync sees open again loses its stored closing date and reason. It
counts as open, and no longer as done or not planned in the week it was closed.

**What isn't counted:**

- **Jira tickets.** Conductor reads only the Jira issues that the owner's query returns, so it can't
  tell which were closed. A repo with only Jira tickets gets the answer of a repo whose closed
  issues were never read: `synced_at`, `open` and `pace` `null`, and no weeks.
- **Umbrellas**, in no number, open or closed, by the rule of the milestones: a ticket with the label
  `umbrella`, or one that a stored ticket names in its `Part k/M of #U` header.
- **Tickets without dates.** Tickets synced before migration 125 have no filed or closing date until
  the next sync, and count in no week. Before a repo's first read, the answer has no counts at all.

A label changed later changes the counts of earlier weeks: the kind is that of the labels now.

### The kind of a ticket

A ticket's kind is the first row that fits, top to bottom: a GitHub ticket by its labels (any case),
a Jira ticket by its issue type. Anything else has no kind. The table is `KINDS` in
`conductor-core/src/tickets/kind.rs`.

| Kind | GitHub labels | Jira issue types |
|---|---|---|
| `bug` | `bug` | Bug |
| `feature` | `enhancement` | Story, New Feature, Improvement |
| `upkeep` | `upkeep`, `documentation`, `refactor`, `performance` | Task |

So a ticket labelled both `bug` and `enhancement` is a bug. A Jira ticket synced before conductor
read the issue type has no kind until its next sync.

## What happened since

```bash
conductor queue recap                                  # the last 12 hours, every repo
conductor queue recap --since 8h --repo alpha
conductor queue recap --since 2026-12-24T22:00:00Z --json
```

What the queue did while you were away (#4004). `--since` is a duration back from now in minutes,
hours or days (`30m`, `8h`, `2d`), or an RFC 3339 time; it is `12h` when left out. A time in the
future, or a value of another form, is refused. `--repo` keeps one repo's items, actions and
cost. MCP `conductor_queue_recap` (`since`, `repo`) and `GET /api/queue/recap?since=&repo=` return
the JSON that `--json` prints.

The recap reads only stored rows: it asks GitHub and git nothing, and changes nothing. Its text
has a summary line, then these sections, each with its JSON field:

| Field | What it is |
|---|---|
| `since`, `until`, `repo` | The window (RFC 3339) and the repo asked for, or `null` for every repo |
| `merged` | The items merged in the window: `item_id`, `repo`, `ticket`, `title`, `pr_number`, `merged_at` (the end of the merge run, else the item's last change), and the cost of the ticket, prepare and merge runs (`ticket_run_cost_usd`, `prepare_run_cost_usd`, `merge_run_cost_usd`, each `null` without a run) with their sum in `cost_usd` |
| `waiting` | The items waiting for a person now, whatever the window: `kind` (`gate`, `failed`, `sign_off`, `already_fixed` or `not_ready`), `reason` (what is asked, as `needs-you` says it), `detail` (the gate's step, or the reason it failed) and `since` |
| `agent_actions` | What an agent did in the window, oldest first: `at`, `kind`, `actor` (`agent`), `repo`, `ticket`, `item_id`, `run_id`, `step_name` (of a gate), `detail` and the `note` it gave, and `key` (`{id, name}`) for an action made with a server key. `key` is left out of a row without one, so such a row reads as before. The text names the key beside the actor: `agent (iPhone)` |
| `not_recorded` | Gate answers from before conductor recorded who answered, in the window: as `agent_actions`, with `actor` `not_recorded` |
| `events` | The other events: `added` (an item queued), `runner_started`, `usage_hold` (the agent pool held for usage, with its reason and end) and `failure_fixed` (a failed attempt of an item that went on), each with `at`, `kind`, `repo`, `ticket` and `detail` |
| `totals` | `cost_usd`: the cost of the agent runs in the window, of the repo with `--repo`, a run that crosses an edge counted for its part inside (as `conductor usage rate` counts it). `run_ms`: the time any of the queue items' runs was going in the window, runs that overlap counted once. `merged`: how many merged |

`runner_started` and `usage_hold` are the machine's, not a repo's, so `--repo` keeps them.

**Who did it.** These actions are stored in the `queue_actions` table with whether a person or an
agent did them, their time, their note and, for a change over the API, the server key it came with:

| `kind` | The action |
|---|---|
| `gate_approve`, `gate_reject` | A gate answered: `workflow gate-approve`, `gate-reject` or `gate-feedback`, the MCP tool, the web route or the TUI. The feedback is the note |
| `approve` | `queue approve`; `detail` says what it did (`start_anyway`, `pass_over` or `sign_off`) |
| `retry` | `queue retry` and the web retries; `detail` is the retry (`resume`, `start_over`, `close_as_fixed`, `use_finished_run`, ...) and its `after:` ticket |
| `fixing`, `fixing_clear` | `queue fixing` setting the mark (its note is the note) and clearing it |
| `recheck` | `queue recheck`; `detail` is `due`, `already_due` or `checking`. `queue answer` records one too, with `answered: <status>` (`answered: due`) |
| `branch_suites_run`, `branch_suites_accept` | `queue branch-suites --run` and `--accept`; `detail` is the base |
| `add`, `move`, `remove` | Over the API (#4536): `POST /api/queue`, `/move` and `/remove`; `detail` is the tickets added, or the items moved (and where to) or removed |
| `pause`, `resume` | `queue pause` and `queue resume`, `conductor_queue_pause` and `conductor_queue_resume`, and `PUT` and `DELETE /api/queue/pause` (#4700). The note is the pause's reason; `detail` is `until <time>` (its `--for`) and `except <ticket> <ticket>`, joined by `; `. A `queue resume` from the CLI or MCP of a queue that wasn't paused adds no row. The milestone report reads them for `paused` |
| `runner_stop`, `runner_cancel_stop`, `runner_drop_holds` | `POST /api/queue/runner/stop`, `/cancel-stop` and `/drop-holds` |
| `hold`, `hold_clear` | `POST` and `DELETE /api/queue/{item_id}/after`; `detail` is `after:<item>`. The hold of a parked item is its retry, recorded as `retry` |
| `watch_mode` | `PUT /api/queue/watch-mode`; `detail` is the mode and its `for` |
| `pool_capacity`, `pool_capacity_reset` | `PUT` and `DELETE /api/pools/{pool}/capacity`; `detail` is the pool and the size |
| `pool_assign`, `pool_unassign` | `PUT` and `DELETE /api/pool-assignments`; `detail` is the workflow, the pool and the repo |
| `ticket_sync` | `POST /api/tickets/sync`; `detail` is the repo, or `all repos` |
| `run_cancel`, `run_pause`, `run_resume`, `run_dismiss` | The run routes `cancel`, `pause` (its reason is the note), `resume` and `dismiss` (`detail` `undo` for `undo=true`); `run_id` is the run |
| `agent_answer` | `POST /api/worktrees/{id}/agent/feedback/{feedback_id}/respond`; `detail` is the question and its agent run. The answer isn't copied |
| `push_device_add`, `push_device_remove` | `POST /api/push/devices` (`detail` is its environment) and `DELETE /api/push/devices/{token}`. The token is never stored |
| `repo_add`, `repo_remove` | `POST /api/repos` (`detail` is the name and the source; recorded when the add starts) and `DELETE /api/repos/{id}` (`repo_id` is the repo, `detail` its name) |

- An MCP tool records an agent.
- The CLI records an agent when `CLAUDECODE=1` is set, as it is in a Claude Code session, and a
  person otherwise. `--actor person` or `--actor agent` on `queue approve`, `retry`, `recheck`,
  `fixing` and `workflow gate-approve`, `gate-reject` and `gate-feedback` wins over the variable.
- The web routes and the TUI record a person.
- **A change over the API** (#4536) adds exactly one row when it succeeds, and a refused one none:
  a call with a `machine` key, one the route refuses, one that fails. A change that core records
  already (a gate answer, a retry, a fixing mark, a recheck) still has its one row, with the key;
  the route adds no second one. A record that fails is logged and the change stands.
- The row has the key's id (`key_id`, as `conductor server key list` shows it) and a copy of its
  name at the time (`key_name`). Revoking the key, or a new key with its name, changes no old row.
  A row from the CLI, the TUI, MCP or a server without keys has both `NULL`.
- runkon's routes (the queue's and the pools') name the key as their actor, where they named `web`
  before; on a server without keys they still say `web`.
- What the runner and workflows do on their own (a gate a resolver answers, a retry the runner
  makes, `workflow resume`) records nothing. A refused change records nothing.
- The gate's step stores who answered it in `gate_approved_by`, which the run, the apps and the
  PR comments show: an agent's CLI answer (under `CLAUDECODE=1` or with `--actor agent`) as
  `agent for <user>`, which the CLI prints too, a person's as their name, and the MCP tool's as
  `mcp`. Every step the API returns has `gate_approved_key` beside it: `{id, name}` of the key the
  gate was answered with, approved or rejected, read from the gate's row; `null` for a gate not
  answered, or answered without a key. Text for a person puts the two together, `sam (iPhone)`:
  `workflow run-show`'s gate line (`approved by sam (iPhone) at …`) and the refusal of a gate that
  was answered already (`already approved by sam (iPhone) at 14:32`).

The recap lists only an agent's actions: a person knows their own. A gate answered before the
migration that added the table (116, in 0.46.0) has no row, so it is listed under `not_recorded`.
Retries, sign-offs, fixing marks and rechecks from before it left nothing to read, so they aren't
shown, and neither are an item removed from the queue, a runner start before the last one, or
holds and failures the database no longer keeps.

## Watch modes and the agent policy

When a session watches the queue for you, conductor decides what it may do with queue items, not the
session's own notes (#3999). The **watch mode** you pick on a machine says what an agent may do
there; each repo's **`[queue.agent]`** policy sets the most any mode may allow in that repo. An agent
may do what both allow. A person is never limited.

### The modes

Three are built in:

| Key | `off` | `day` | `night` |
|---|---|---|---|
| `answer_holds` | false | true | true |
| `answer_gates` | `[]` | `[]` | `["plan", "review_stop", "pipeline", "removed_tests"]` |
| `retry` | false | true | true |
| `fixes` | `"none"` | `"none"` | `{ attempts = 1, longest = "1h" }` |
| `cost_cap_usd` | none | 20 | 20 |

`~/.conductor/config.toml` changes them or adds others, so each machine has its own:

```toml
[queue.watch_modes.night]
fixes = { attempts = 2, longest = "1h" }   # the other keys keep night's built-in values

[queue.watch_modes.weekend]   # a new mode: keys left out have off's values
retry = true
fixes = "none"
```

`off` can't be changed. An unknown key or gate kind, a mode name that isn't letters, digits, `-` and
`_`, or a cap that isn't above 0 is an error in the config that names it.

**`fixes`** is how far an agent may go with fixes: `attempts`, how many `queue fixing` marks it may
set on an item since it was queued, and `longest`, the longest a mark lasts. Both parts are needed:
`attempts` is 1 or more, and `longest` a duration of a minute or more (`"90s"`, `"30m"`, `"1h"`).
`"none"` means an agent may not mark an item as being fixed. A missing part, 0 attempts, a
`longest` under a minute or a bare number is an error that names the part. Left out, `fixes` keeps
the value it is laid over, as the other keys do. Its old names are in
[Old setting names](../pipeline/README.md#old-setting-names).

### Picking one

```bash
conductor queue watch-mode                  # the mode in force, until when, what it allows, the modes
conductor queue watch-mode night --for 10h  # night for ten hours, then off
conductor queue watch-mode day              # day until it is changed
conductor queue watch-mode off
```

The mode is stored in the database (in `_conductor_meta`), not in the config, and applies at once.
`--for` takes `30m`, `10h` or `2d`; when the time is up the mode is `off` again. The default is
`off`, and so is a mode set earlier that the config no longer has. `--json` prints `mode`, `until`
(RFC 3339, or `null`) and `limits` (the five keys, with `fixes` as `null` or
`{ "attempts": 1, "longest": "1h" }`).

`queue status` prints a `Watch mode:` line, and `queue status --json`, MCP `conductor_queue_status`
and `GET /api/queue` have `watch_mode` with the same fields. `PUT /api/queue/watch-mode` with
`{"mode": "night", "for": "10h"}` sets it, for the apps.

**Only a person changes the mode.** `queue watch-mode <mode>` in an agent's shell (`CLAUDECODE=1`,
also with `--actor person`, or with `--actor agent`) is refused, and no MCP tool sets it.

### The repo's policy

`[queue.agent]` in `.conductor/pipeline.toml` has the same keys:

```toml
[queue.agent]
answer_holds = true
answer_gates = ["plan", "review_stop", "pipeline", "removed_tests"]
retry = true
fixes = { attempts = 1, longest = "1h" }
cost_cap_usd = 20
```

It is read from the repo's registered checkout each time it is needed, as `[[queue.hold_merge]]`
is, so a PR can't widen its own item's policy. A key it leaves out has `off`'s value. For each key
the stricter of mode and policy applies: false over true, the gate kinds both list, no fixes when
either has `"none"`, else the fewer attempts and the shorter `longest`, each on its own. A policy
without `cost_cap_usd` leaves the mode's cap.

**A repo without `[queue.agent]` allows agents nothing**, in every mode, and so does one whose
`pipeline.toml` can't be read. conductor-ai's own policy has `night`'s values,
except a `cost_cap_usd` of 30.

### What is checked

The caller is a person or an agent, as [What happened since](#what-happened-since) records it, with
one difference: `CLAUDECODE=1` limits the CLI even with `--actor person`, which changes only what is
recorded. `--actor agent` limits it too. An MCP tool is always an agent's. The CLI outside an
agent's shell, the TUI and the web routes are a person's and are never limited.

| Action (CLI, MCP) | Needs |
|---|---|
| `queue recheck`, `queue answer` | `answer_holds` |
| Approve or reject a gate, `queue approve` for a sign-off | the gate's kind in `answer_gates` |
| `queue retry` (any option, also `--after` and `--close-as-fixed`) | `retry` |
| `queue fixing` (setting a mark) | an attempt of `fixes` left for the item; the mark lasts at most its `longest` |
| `queue retry` of an item whose agent step stopped at its turn limit twice in a row ([A step stopped at its turn limit](#a-step-stopped-at-its-turn-limit)) | `retry`, and also: no agent retried such a park of the item before, the worktree changed between the two stops, and the item's recorded cost is under its `cost_cap_usd` |
| `queue approve` of a ticket held as not ready, or held only by blockers that aren't synced tickets (start it anyway) | a person |
| A gate of a kind not listed below, a release's gate, a criterion only a person can check | a person |

- **Gate kinds:** `plan` (a plan's approval), `review_stop` (an iterate-pr stop or pushback),
  `pipeline` (a review withheld because the PR changes the pipeline: a merge gate's sign-off, and
  `queue approve` of a `sign-off` item), `removed_tests` (a merge gate for removed or changed tests,
  and an iterate-pr stop whose `review_stop_reason` has `sign_off`). A merge gate that asks again
  about a finding accepted before its code changed is `review_stop` too (#4520). A gate that asks for several
  reasons needs all of them allowed. A gate whose kind can't be told, and one that only asks for a
  confirmation, is a person's.
- Every gate an agent answers is checked, in a queue item's run or not, against the policy of the
  run's repo.
- **The attempts of `fixes`** count the item's `queue fixing` marks set by an agent since it was
  queued, also those set under `CLAUDECODE=1 --actor person` (their `queue_actions` row has the
  detail `limited`). A longer `--for` is cut to `longest`. Clearing a mark isn't limited.
- **A turn-limit retry** counts the item's retries by an agent of such a park since it was queued,
  also those made under `CLAUDECODE=1 --actor person` (their `queue_actions` row has the detail
  `turn_limit`). A diff that couldn't be read counts as no change. `agent_may` and the
  in-agent's-hands rule give the same answer.
- **A refusal** changes nothing. The CLI exits 74 (`QueueAgentRefused`), and an MCP tool's error
  starts with `agent_not_allowed:`. The message names the mode, the key, and whether the mode, the
  repo's policy or the rule that only a person takes the action refused it. A gate only a person
  answers says why: `this gate is a person's: it has 1 criterion only a person can check (it also
  asks for pipeline)`, `it is a release's gate`, `it only asks for a confirmation`, `its kind isn't
  plan, review_stop, pipeline or removed_tests` or `its kind can't be told`.
- `queue add`, `remove`, `pause`, `move` and `pool` aren't checked. Merging outside the queue,
  starting or approving releases and force-pushing are never an agent's; no key allows them.

**Whether an agent may answer it now** (#4514). An agent needn't learn it by trying: in the JSON of
`queue status`, `queue wait` and their MCP tools, each item whose request is a waiting gate, a
sign-off, a held check or a failure has `agent_may`, and a `waiting_gate` has the same value:

| Field | Is |
|---|---|
| `allowed` | true when an agent's call would be taken now |
| `kinds` | the gate kinds the answer gives: a gate's (a gate only a person answers lists what it also asks for), `["pipeline"]` for a sign-off, `[]` for a recheck or a retry |
| `reason` | `null` when allowed, else the refusal's own text: the mode, the key and who refused |

It is worked out by the same check as the refusal, under the mode in force at the time of the call
and the repo's `[queue.agent]`, so the two can't differ. A gate is checked as its approval, a
sign-off as `queue approve`, a held check as `queue recheck` (starting it anyway is a person's in
every mode), and a failed or already-fixed item as `queue retry`. An item with none of these has no
`agent_may`, and `GET /api/queue` doesn't set it. The text of `queue status` (in WAITS ON) and of
`queue wait` (on the request's first line) adds `(a person's)` to a request no agent may answer now,
which in `off` is every one.

The queue runner and the run engines are neither a person nor an agent: `queue run --foreground`,
`workflow run --background`'s engine and `workflow launch-detached` remove `CLAUDECODE` from their
environment, and `queue run` and the MCP server start them without it. So a runner started from an
agent's shell works as one started from any other. An agent step's own shell has `CLAUDECODE=1`
again, as Claude Code sets it.

### What a person is told of

A mode says what an agent **may** do, not that one is watching. So a person is told of a request
(what `needs-you` lists: a gate, a question, an item that failed, is held or needs a sign-off)
unless it is **in an agent's hands** (#4473). It is while all of these hold:

1. **Allowed:** the mode in force and the repo's `[queue.agent]` let an agent act on it, by the
   check in [What is checked](#what-is-checked): a gate needs its kinds in `answer_gates`, a
   sign-off `pipeline`, a failed or already-fixed item `retry`, a ticket held as not ready
   `answer_holds`. Anything only a person does stays the person's.
2. **Watched:** an agent's `queue wait` that covers the item's repo is running in a live process,
   or returned less than `[queue] agent_minutes` (default 15) ago, while the session works on what
   it reported. A wait whose process is gone without having returned doesn't count, and **a wait a
   person started never does**.
3. **Not left:** the latest such wait didn't name the ticket in `--ignore`. `--ignore` gives it to
   its owner, who is told at once. A wait given `--since` doesn't leave the items its cursor
   reported: they stay in the agent's hands.
4. **Not too long:** it began to wait less than `agent_minutes` ago, or a `queue fixing` mark on it
   lasts.

When one of them stops holding, the request is the person's and they are told then. A request
outside the queue has no watcher, so it is always the person's. A failed run outside the queue is
the exception: `needs-you` lists it, but `workflow_run.failed` already tells of it, so it gets no
notice of its own and isn't in the count at the end of a mode (#4637). In `off` an agent may do
nothing, so everything else is told of.

**Recorded waits.** Every `queue wait`, from the CLI or the MCP tool, is recorded in the database
(`queue_watches`): who started it (an agent for the MCP tool and the CLI under `CLAUDECODE=1`, else
a person), its process, the repos it covers, the items its `--ignore` named, and when it returned
and with what. A returned wait is kept for a day.

**`notify`** in `[queue.watch_modes.<name>]` says what a person is told of while the mode is in
force. It is a key of the machine's modes only: in a repo's `[queue.agent]` it is refused with its
own message.

| Value | The person is told of |
|---|---|
| `unhandled` (the default, in all three built-in modes) | what is not in an agent's hands |
| `all` | every request, at once |
| `none` | nothing; when the mode ends, one notice says how many requests wait, and none when nothing waits |

An unknown value is an error in the config that names the table and the key.

The notices are the hook events `needs_you.waiting` and `needs_you.done`
([Notification hooks](notification-hooks.md#moving-a-hook-to-needs_youwaiting)), fired by the TUI
and the API server. `needs_you.waiting` fires once per request, also with several conductor
processes running and after a restart, with `left_by_agent` when an agent ignored it or ran out of
time; `needs_you.done` fires once when a request told of is answered or gone. `GET /api/needs-you`
gives each request a `handling` (`in_agent_hands`, `until`, `left_by_agent`, `reason`), and
`queue status --json` gives an item with a request `agent_handling` with the same fields; a request
in an agent's hands stays in both lists. `conductor.idle` names `needs_you` as its reason only for
a request that is the person's.

### The cost cap

While a mode with a `cost_cap_usd` is in force, the runner enforces the cap on every item of each
repo, made stricter by the repo's `[queue.agent]` (a repo without one gets the mode's cap). When the
recorded cost of the item's run and its child runs (as `queue status` shows it) goes over the cap,
the running step finishes, the run stops before the next one, and the item is parked as failed with
a reason that names the cost, the cap and the mode. A person's `queue retry` goes on where the run
paused, with no step (#4561): the step it paused before has no row yet and may be an `if`, so it
isn't named. A pause inside a child run resumes that same child run in place, so the steps it
finished don't run again. The item isn't stopped again at the same cap: only a higher cap, set
later, applies to it again. `queue retry --from-step <step>` still runs that step again, and at a
`workflow:<name>` step starts a fresh child. `queue retry --start-over` forgets the cap it stopped
at.

## Config

```toml
[queue]
max_concurrent = 1   # agent steps of ticket runs going at once; a run gives its slot back between
                     # its agent steps and while it waits at a human gate. 0 counts as 1.
                     # Change it without a restart: conductor queue pool set agent <n>
poll_secs = 10       # the longest wait between polls; the runner polls sooner when something happens
recheck_after_seconds = 90  # a held ticket that changed is checked again once it has been
                            # unchanged this long; each change starts it over. 0 checks at once,
                            # and more than a year counts as a year
min_free_disk_gb = 20       # whole GB: below this on the file system of [general] workspace_root
                            # or of the temp folder, nothing new starts; 0 turns it off. See
                            # "Disk space holds"
stall_margin = 2.0          # a step is slow past its usual time (p95) times this; 1 or more
stall_floor_minutes = 10    # no limit is below this; also how long a stalled step made no progress
stall_window_days = 90      # runs older than this don't count toward the usual time
stall_max_samples = 50      # nor do any but the latest this many
stall_min_samples = 20      # with fewer in the repo use all repos, and with fewer there the default
stall_default_minutes = 45  # the limit of a step with too little history
stall_repeat_minutes = 30   # how often `queue wait` reports a step that stays stalled
agent_minutes = 15          # how long a request may wait in an agent's hands; 0 counts as 1.
                            # See "What a person is told of"
trusted_authors = ["my-bot[bot]"]  # logins whose tickets start like an owner's. See
                                   # "Tickets nobody has read, and untrusted authors"

[queue.pools]        # places in the pools that repos name for their own steps
compute = 2          # builds and test suites; 2 places when it isn't listed
simulator = 1        # 0 counts as 1; any other pool that isn't listed has one place

[queue.priority]     # who gets the next free place: see "Who gets the next place"
merge = 0            # ranks 0-9, lower first
prepare = 1
review = 2
implement = 3
max_wait = "30m"     # a waiter older than this moves up one rank; "0" turns it off

[queue.watch_modes.night]  # change a built-in watch mode, or add one: see "Watch modes"
fixes = { attempts = 2, longest = "1h" }
notify = "unhandled"       # what a person is told of in it: unhandled (default), all or none

[[queue.pool_assignments]]  # the pool that a workflow's runs use
workflow = "review-pr"      # or "*" for every workflow without an entry of its own
pool = "agent"              # one of the queue's own pools, one of [queue.pools], or "none"
runs = "outside"            # "outside" (the default), "queue" or "all"
repo = "my-repo"            # only for this repo; leave it out for all

[general]
auto_resume_limit = 3  # how often the runner resumes a run whose engine died; 0: never

[repos.my-repo]
queue_check = false  # don't check this repo's tickets before they start (default: checked)
start_during_merges = true  # start ready items while a merge into their base is pending (default: off)

[repos.my-repo.queue.priority]  # this repo's ranks, key by key over [queue.priority]
review = 1
```

`[queue.watch_modes]` is read by each command, MCP call and runner poll, so a change applies at
once; the API server reads it when it starts. See
[Watch modes and the agent policy](#watch-modes-and-the-agent-policy).

The `stall_*` keys are for [slow and stalled steps](#slow-and-stalled-steps). `queue wait` and `queue
status` read them, not the runner, so a change applies from the next command or MCP call; the API server
reads the config when it starts. A margin below 1, a 0 in any other of them, or a
`stall_min_samples` above `stall_max_samples` is an error in the config.

The runner reads the rest of `[queue]`, `[queue.pools]`, `[queue.priority]` (and each repo's),
`[[queue.pool_assignments]]` and `auto_resume_limit` when it starts: stop it and start it again after a change. The API server and the MCP server read them when
they start too. To change a size without a restart, set it
[live](#changing-a-pools-size-live), which wins over the config until it is reset. A pool is assigned
live the same way ([Which workflows use which pool](#which-workflows-use-which-pool)). A pool taken
out of `[queue.pools]` has one place again from then on.

`start_during_merges` ([Starting while a merge is pending](#starting-while-a-merge-is-pending)) is
read by the runner when it starts, and by `queue status` and the other commands each time they run:
restart the runner after a change, or the two disagree about which items wait.

`[queue.pools]` can't size the queue's own pools: `agent` is refused because its size is
`max_concurrent`, and `check` and `merge` have one place unless they are set live. Such a name is an
error in the config, so every `conductor` command reports it until it is fixed. `external` is
refused too: it has no limit, so it has no size. `compute` isn't one
of them: it always exists, and `[queue.pools]` sizes it.

## How it is built

The queue runs on two crates of [runkon](https://github.com/runkon/runkon) (#3915): `runkon-queue`,
a work queue with phases, and `runkon-pool`, resource pools with limited places. Conductor is the
host that answers their questions about tickets.

| runkon | conductor |
|---|---|
| the items, their order, and the phase and park each is in | what a ticket is, its repo, worktree, PR, sign-off and holds (the item's payload) |
| the runner's lease, the pause and the stop request | `conductor queue ...`, the MCP tools, the API, and what `queue status` shows |
| the pools: who has a place, who waits, in which order | which pool a run uses and how big it is |
| starting a phase's run once, counting failed starts, resuming a suspended or dead run | whether an item may start (blockers, usage, the base), its worktree and its inputs |
| moving an item on when its run ends | what the end of a run means: approved, already fixed, failed, needs a sign-off |
| `queue retry --after` | the base merge before it, merges made outside the queue, `queue hold`, being-fixed marks, the rules of `hold_merge` and `finish_on_approve`, the base checks, the retries of a merge that failed on a transient GitHub error |

An item goes through up to four of these **phases**, each with a workflow run of its own:

| Phase | Run | Pool | Size |
|---|---|---|---|
| `check` (only an item that is checked) | `qualify-ticket-comment` | `check` | 1 |
| `run` | the item's workflow, `ticket-to-pr` by default | `agent` | `[queue] max_concurrent` |
| `prepare` (only in a repo with `merge-prepared`) | `prepare-merge` | `agent`, a place per agent step | `[queue] max_concurrent` |
| `handoff` (only an item a `finish_on_approve` rule with a `workflow` matches; it replaces `prepare` and `merge`) | the rule's `workflow` | `agent`, a place per agent step | `[queue] max_concurrent` |
| `merge` | `merge-prepared`, or `verify-and-merge` in a repo without it | `merge:<repo>/<base>`, one per repo and base branch | 1 |

The pools are the built-in ones: [an assignment](#which-workflows-use-which-pool) can give each
workflow another.

A script step that a repo gives a pool of its own ([below](#a-pool-for-a-repos-own-step)) also takes
a place in that one; its size is `[queue.pools]`, one place by default. The pipeline base's builds
and test suites take a place in [`compute`](#the-compute-pool), which has 2 by default.

| Pool | Who takes a place | Size |
|---|---|---|
| `compute` | the base's CPU-heavy script steps of a queued run | `[queue.pools] compute`, 2 by default |
| [`external`](#the-external-pool) | the script steps of a queued run that wait on GitHub's CI or another outside source | no limit |

The states of `queue status` (`pending`, `ready`, `running`, `gated`, `approved`, `preparing`,
`prepared`, `merging` and so on) are conductor's reading of the phase. They are stored in runkon's
item as JSON text, so the `prepare` phase and its states needed no database migration (#4217). A
binary older than 0.40.0 can't read an item in the `prepare` phase: upgrade all installed binaries
together. The code is in `conductor-core/src/queue/runkon/`:
`host.rs` answers runkon's questions, `passes.rs` does what it has no question for, `mapping.rs`
translates an item, and `run_loop.rs` is the runner's process.

**Reading the queue** (#4147). `queue status`, the MCP tools, the TUI and `GET /api/queue` read it
through `runkon-ops`, in one place: `read_queue` in `conductor-core/src/queue/ops.rs`. runkon lists
the items and decides the waits that are the queue's own; conductor adds what only it knows and
words the result (`item_wait.rs`). An item shows one wait, the first of these that applies:

| Wait | Who decides it |
|---|---|
| what a person has to answer or fix | conductor |
| another item it is parked behind, a person who merges the PR, the retry after a transient error | conductor |
| a blocker held for a person or handed off (its PR's merge), `queue hold --after`, `queue retry --after`, a merge ahead, its run's place in a pool, its run's usage limit | conductor |
| open blockers, a conflict with the base, the queue pause | runkon |
| a stopped runner | conductor, which also checks that the runner's process is there |
| the usage hold of a `ready` item | conductor, from the runner's notes |
| a held start | runkon, from the reasons the runner stored |
| its place in line | conductor, counted over the `ready` items |

runkon answers from its own tables, and asks conductor whether a ticket's blockers are done and
which pool an item would use. Neither answer asks GitHub: `queue status` does that before the read.
An item whose stored data can't be read is left out and logged, and the API lists it without a
`detail`. Any other failure fails the whole read, so a part of the queue is never shown as all of it.
`queue wait` has its own loop, because it reports events and not waits.

**Changing the queue** (#4148). `queue add`, `move`, `remove`, `clear`, `retry`, `fixing`, `pause`,
`resume` and `stop`, their MCP tools and the API's routes go through `runkon-ops` too. runkon makes
the change in one fenced write, reads the item again when another process wrote it meanwhile (5
tries), and refuses what it knows: an item whose run hasn't ended, an option that a park doesn't
offer, a cycle. Conductor adds, in `conductor-core/src/queue/`:

- **What it refuses itself** (`may` in `ops.rs`): an approved item whose merge may start isn't
  removed, a resume needs a step its run has, a retry can't wait for an item that needs a person.
- **How a ticket becomes an item** (`new_item` in `ops.rs`): the umbrella rule, the check that its PR
  didn't merge, the milestone's base, and whether it is checked first.
- **Its part of a retry** (runkon's `change` hook in `ops.rs`): the runs the item forgets, the step
  it resumes from and the phase a merge goes back to, in the same write. Right after the write, the
  caller (the CLI, the MCP tools, a resume and the API) releases the items parked behind it and
  forgets the verdict a `check_again` runs for. A parked item's `park.options` are the retries of
  its `retry` object (the `retry_options` hook).
- **The limits of a pause, and its notes about a stop** (the `may_change_queue` and
  `queue_changed` hooks): a pause's reason and time, the noted stop that wakes the runner, and the
  noted usage hold that `drop-holds` forgets.
- **The limits of a being-fixed mark**, also for `POST /api/queue/{item}/fixing`: a note of at most
  200 characters, at most 24 hours, and only a failed item.
- **Its words** (`change.rs`), which the CLI and the MCP tools show for a refusal.

`queue hold --after` is runkon's `after` hold on the merge phase, which accepts an item that is
done already. `queue approve` is conductor's alone.

The items, the runner and the pools are in `runkon_queue_*` and `runkon_pool_*` tables in
`conductor.db` ([tables](architecture.md#database)).

## What the runner does each poll

**What wakes the runner** (#4130). The runner polls as soon as something is written that can let
work start: a run ends or suspends for a place, a place is given back, a gate is answered (from the
CLI, MCP, the API or the TUI), an item is added, retried, moved or let go from a hold
(`queue hold --clear` too), a pause or a usage hold is cleared, a pool is resized, or
`queue stop` is asked. Each of these raises a counter in the database (`runkon_wake`) in the same
transaction as the write, and the runner reads it ten times a second while it waits. Two polls
start at least half a second apart, so a burst of events costs one poll per half second. `poll_secs`
is the longest wait when nothing happens: it covers what has no event, such as leases and time
limits that run out and usage holds that end by themselves. A run's end reaches what follows it in
two polls, one that moves the item on and one that starts its next step (a poll that moved an item
is always followed by another, half a second after it started), so the next step starts within about
a second instead of up to two `poll_secs`.

A woken poll asks GitHub no more often than polls every 10 seconds did: the lookups below keep their
limit of once a minute, and after an item moved they are asked afresh at most once every 10
seconds. The merge holds of an approved item (`[[queue.hold_merge]]`) are read when the runner
first sees it approved, then at most once a minute.

Right after the machine wakes from sleep every lease looks expired, so the runner skips its polls
until live engines had time to renew theirs, whatever wakes it. Before each poll it also looks
whether its database file is still there ([When the database is gone](#when-the-database-is-gone)).
Then, at each poll:

1. **Merges made outside the queue.** Marks `merged` an item parked at merge (`verify-and-merge`
   refused it, it needs a sign-off, or it is held for a person to merge), or `handed_off`, whose PR
   a person merged into its base (#3880, #4076). A held or handed-off item whose PR was closed
   without merging is parked as failed instead (#3920). The PR is the item's `pr_number`, else the PR from its worktree branch, looked
   up in the base's merged PRs. A failed run isn't asked about: its PR was never reviewed. This asks
   GitHub, so it runs at most once a minute.
2. **Dependents.** Re-derives which queued items depend on one that failed, needs a sign-off or is
   already fixed, and makes them wait behind it (see [Failures and retry](#failures-and-retry)).
3. **Waits that are over.** Runs the merge again of an item that failed on a transient GitHub
   error once its retry time came ([A transient GitHub error](#a-transient-github-error)), brings
   the new base into the worktree of an item whose
   `queue retry --after` is due, releases or ends the merge holds
   ([Holding a merge until another ticket merges](#holding-a-merge-until-another-ticket-merges)),
   ends the being-fixed marks that ran out, with a notification each, and holds or hands off the
   PRs a person merges ([Merges held for a person](#merges-held-for-a-person),
   [Finishing without merging](#finishing-without-merging)).
4. **Base checks.** About once a minute reads the head of each base with `prepared` items from
   `origin`, and queues checks when it moved. Acts on the check in flight and starts the next
   ([Bringing the new base into the next PRs](#bringing-the-new-base-into-the-next-prs)).
5. **runkon's poll.** Renews the runner's lease and the places of the items in flight, resumes the
   runs whose engine died ([After a restart](#after-a-restart)), gives each free place to the next
   run or item in line, in queue order, and then looks at the runs of the items:

   | The run | The item becomes |
   |---|---|
   | live, a human gate waiting, in its own steps or in a called workflow | `gated` |
   | live again after the gate was answered (approved, or rejected with another round) | `running`, at this poll |
   | waiting for a free slot (also right after a gate was answered) | `running`, with `waiting_for_slot` |
   | completed, its last `review-pr` run approved | `approved`, with the PR number |
   | completed, a person approved `iterate-pr`'s review stop or pushback gate after its last review | `approved`, with the PR number ([accepted findings](workflow/verify-and-merge.md#accepted-findings), #3853, #3865) |
   | completed after its plan found the ticket already fixed (`report-already-fixed`) | already-fixed, with the reason, with a notification (see [Already fixed](#already-fixed)) |
   | completed without an approved review | failed, with the reason, with a notification |
   | failed | failed with `failed at <step>: <its error>`, with a notification. When verify's checks failed, the reason is `<check> failed[ (+N more)]: <its first error line>` instead, one line of at most 300 bytes (#4513) |
   | cancelled, or deleted | failed with the reason, with a notification |
   | failed on a usage limit with a resume pending (#3492) | stays `running`: it will be resumed |
   | failed on a usage limit, and a person cancelled its wait (#4361) | failed with `failed at <step>: <its error>`, with a notification; `queue retry --from-step` [resumes it](#resuming-a-queue-items-run) |

   So an item is `gated` only while its run, or a run it called, has a gate a person hasn't
   answered. The poll after an approval, or a rejection that starts another round, makes it
   `running` again (#4226).
   A `merging` item is watched too: see [Merging](#merging). A usage-limit failure is not a
   failure, see [Usage limits](#usage-limits).
6. **Notices.** Announces the tickets held as not ready together (`queue.items_not_ready`), and,
   when the queue goes from something to run to nothing, fires `queue.empty`.
7. **Merged worktrees.** Starts the cleanup of a merged item's worktree and takes the result of the
   last one, without waiting for either
   ([Cleaning up after a merge](#cleaning-up-after-a-merge)).
8. **Device suites.** For each base branch with `[queue.branch_suites]`, settles the run of its
   device suites that ended and starts the next one when the merges counted reach the setting
   ([Device suites on the base branch](#device-suites-on-the-base-branch)). It runs after runkon's
   poll, so the merge that reaches the count starts its run in the same poll.
9. **Releases.** At most once a minute, before runkon's poll, checks each release that items wait
   for or go into: creates the next branch of one that shipped, announces one ready to ship, flags
   tickets that left their milestone, and holds the items whose pipeline base needs a newer
   conductor ([Waiting for a release to ship](#waiting-for-a-release-to-ship)).

**Starting a `ready` item** takes the usage admission check (#3491), a place in the `agent` pool (or the
assigned one), and a worktree cut from the freshly fetched `origin/<base>`. An item is skipped while another one with the
same repo and base is `approved`, or `merging` and not waiting at a gate (see [Merging](#merging)). A
usage refusal leaves the item `ready` and holds ticket runs and checks, not merges, until the window
resets (15 minutes when the refusal names no reset time); see [Admission holds](#admission-holds). An
item readied by `queue retry --from-step` resumes its run instead, through the same checks.

**A start that fails** fails the item at once when waiting can't help (a missing workflow or
checkout, an invalid input, a deleted repo). A failure that may pass (a `git`, `gh` or I/O error, a
launch error) is tried again at the next poll and fails the item after **3 attempts**. The count is
stored with the item, so a restart of the runner doesn't start it over. A busy database doesn't
count: the runner tries again until it isn't.

**Nothing starts twice.** The run is created and recorded on the item before its process starts. A
new runner goes on with it, and starts a run again that still has no engine after 2 minutes, which
counts as a failed start.

**One runner.** The runner holds a lease of 3 polls, at least 60 seconds. `queue run` replaces a
runner whose lease ran out.

## Gates and slots

`max_concurrent`, or the size [set live](#changing-a-pools-size-live), counts **agent steps**, not
items. A ticket run takes a slot (a place in the `agent`
pool) before an agent step. It keeps the slot for an agent step that follows directly, unless the pool
has become too small, and gives it back before anything else. So while it runs a script or waits at a
gate, another run's agent step or the next `ready` item can have it. A run that needs a slot when none is
free is **suspended**: its process ends, the run is `waiting`, and the queue runner resumes it once it
has its place. So more than `max_concurrent` items can be `running` or `gated`, with at most that many
agents at work.

- **Places go by stage, then queue order.** When one is free, the waiting run or `ready` item whose
  ticket is closest to merging gets it, and among those of one stage the one that comes first in the
  queue; a `queue move` meanwhile counts. The order in which gates were answered doesn't matter. See
  [Who gets the next place](#who-gets-the-next-place).
- **The answer to a gate and its note are recorded straight away** (#3801). A ticket run goes on to
  its next agent step, and waits there if no slot is free. When the pool is full at the time of the
  answer, the reply to it (CLI, MCP, API and TUI) says that the run is waiting for a slot.
- **A suspended run needs a runner.** Without one it stays `waiting`; start it with
  `conductor queue run`. A run that finds a free place goes on without a runner.
- **Waiting for a slot is free of side effects.** No process runs, nothing reaps the run, and the
  gate's timeout isn't checked any more. Cancelling the run works as usual.
- **A usage admission hold doesn't apply:** the run was admitted when it started.
- **Child runs** take their places as part of the item's run.
- **A run started outside the queue takes no agent place by default,** and its agent steps neither
  wait for the queue nor hold it up. With [a pool assigned](#runs-outside-the-queue-in-a-pool) they
  take turns in that one. Its script steps take their pools' places as a queued run's do, ahead of
  the queued runs' waiters.
- **A merge run's agent steps need no slot.** It has its own pool: see [Merging](#merging).
- **No deadlock between pools.** A run holds at most one place of its own, and gives it back before
  it asks for the next: a step that waits for `compute` or `simulator` holds no `agent` place, and
  one that waits for `agent` holds no `compute` place. A script step that holds `compute` runs to
  its end without waiting for anything. The only place held while waiting is a merge's
  `merge:<repo>/<base>`, and no holder of `compute` waits for a merge pool, so a merge that waits for
  `compute` goes on when a ticket run's suite ends. `[step_pools]` names script steps only
  ([`resource_call_errors`](../conductor-core/src/pipeline/resources.rs)), so an agent step never
  takes a `compute` place. Tests: `a_run_waiting_for_compute_holds_no_agent_place` and
  `a_merge_that_waits_for_compute_goes_on_when_a_verify_ends` in
  `conductor-core/src/queue/runkon/host_tests/acceptance.rs`.

`queue status` shows a suspended ticket run as `running`, with `waiting_for_slot`. `conductor workflow active` says what each such run waits for, and `--json` has it in the
run's `wait`.

### A pool for a repo's own step

Some scripts can't share the machine: a repo's iOS tests need the one simulator, for example. Such a
repo gives the step a pool (#4094) in its `.conductor/pipeline.toml`:

```toml
[step_pools]
verify = "simulator"
```

Its queued runs then take turns at `verify`, as they do at agent steps: a run that finds the pool full
is suspended, with no script started and no time limit running, and goes on in queue order. It holds
no agent slot meanwhile, so a third run's agent can work. A run has one place at a time: it gives
`simulator` back before it takes a slot for `fix-verify`, and waits for it again at the next
`verify`. Repos that name the same pool share it.

- **The size** is `[queue.pools]` in `~/.conductor/config.toml` ([Config](#config)). A pool without one
  has one place.
- **Which steps** can be named, and how it is checked:
  [pipeline/README.md](../pipeline/README.md#a-pool-for-a-script-step-step_pools).
- **A merge run takes these places too,** and keeps its place among the merges while it waits.
- **A step in an `always` block** waits inside its run's process, because such a step can't suspend.
- **A place is given back when its step ends, and a cancel ends a running script step** (#4291). The
  script's process group gets SIGTERM, then SIGKILL after 10 s, in nested runs too. So the place is
  free within that grace period, give or take a second or two, and `queue pool list` can still show
  the holder until then. Two things aren't stopped: a process that left the group (`setsid`,
  `launchd`), and the script of a run whose engine process has died. That run's place stays held
  until its lease runs out.
- **Only the queue's own runs take these places.** A script that also runs elsewhere, in a run started
  outside the queue, in an agent's tool call (such as a single test that the `verify-acceptance` agent
  of a merge runs) or in a terminal, takes the place itself, with the next section's command. Then the
  repo needs no lock of its own.

### A pool place around a command

`conductor queue pool run` runs any command with a place in a pool (#4153), whoever starts it:

```bash
conductor queue pool run simulator -- .conductor/scripts/ui-test.sh --fast
```

It waits in line, runs the command, gives the place back and exits with the command's exit code.

- **When it has to wait** it says on stderr who has the place and who is ahead in line, and again when
  that changes. It asks every 5 s. When the pool has room, nothing is printed.
- **A place its run has already counts.** When its run, a run above it or the queue item it works for
  has the pool's place, the command starts at once and takes none. So a script can always use the
  command, also as a step that `[step_pools]` gives a place, and one wrapped command can run another. It
  knows its run from `CONDUCTOR_WORKFLOW_RUN_ID`, which every script and agent step gets.
- **Which pool.** Any pool a step can name, except `agent`; `check` and `merge` are refused too. One
  without a size has one place.
- **Where it stands in line.** In a run of a queue item, with that item, by its
  [stage and position](#who-gets-the-next-place) when it starts to wait. Otherwise ahead of the queue,
  as a [run started outside it](#runs-outside-the-queue-in-a-pool).
- **`--max-wait 10m`** gives up after that time: the command doesn't run. Without it, it waits as long
  as it takes.

| Exit code | Meaning |
|---|---|
| the command's | it ran; 128 + the signal when a signal ended it |
| 75 | `--max-wait` ran out, and the command didn't run |
| 127, 126 | there is no such command, or it can't be executed |
| 1 | conductor refused or failed before the start, with the reason on stderr |

- **Signals.** SIGINT, SIGTERM and SIGHUP go to the command and everything in its process group. What
  is left after 10 s is killed. Then the place is given back, and the exit code is 128 + the signal.
  While the command still waits, a signal takes it out of line. Under `nohup`, SIGHUP does nothing.
- **Input and output.** stdout and stderr are the command's own. stdin is passed on, except a terminal:
  then the command reads an empty one.
- **A lease of 60 s,** renewed every 20 s. When the wrapper is killed with SIGKILL, its place ends
  within about a minute, also when no queue runner is there.
- **A lost place.** When the machine slept for longer than the lease, somebody else may have got the
  place. The command goes on, a warning says so on stderr, and it stands in line for a place again.
- **Who sees it.** `queue pool list` and `/api/pools` list the command as a holder or waiter:
  `ui-test.sh (alpha#41, ticket-to-pr at implement)`, or `ui-test.sh (pid 4242)` outside
  a run. `queue status` prints a line for each, and its JSON has them in `runner.pool_processes`
  (`pool`, `label`, `has_place`, `since`). The label shows the program's name and none of its
  arguments, so a secret in them doesn't show.
- **`command`** (#4808). In `GET /api/pools`, `queue pool list --json` and the MCP tool
  `conductor_queue_pool_list`, each holder and waiter that is a command has a `command` beside its
  label, so a client needs to read nothing from the label, which is for people:

  ```json
  "command": {
    "program": "ui-test.sh",
    "purpose": null,
    "run_id": "01MB968C4YCJMF8FA38DJQ5DMH",
    "step": "implement"
  }
  ```

  - `program`: the program without its directory and its arguments, as the label shows it. No
    argument shows in any field.
  - `purpose`: the `--label`, or `null` without one.
  - `run_id`, `step`: the run and step that started it, from its environment: the innermost run, as
    for a `run` holder. Both are `null` outside a run, and for a run that doesn't exist.
  - `GET /api/pools` also gives such a command the `item_id` of the queue item whose run, or the root
    of that run's tree, is `run_id`, as [for runs](#showing-an-item-stage-and-display). It is absent
    when there is none.
  - A command that an older conductor started has `"command": null`: nothing is known about it. A run
    and a queue item have no `command`.

  conductor keeps these in a table of its own, `queue_pool_commands`, by the holder's ID. A command
  writes its row each time it asks for a place and deletes it when it ends. The row of a command that
  was killed goes once its place and its place in line are gone and the lease ran out: the next command
  that polls deletes it, and so does the queue runner.
- **What it is for** (#4385). `--label "Test the parser"` goes in front, and the program's name moves
  into the brackets. Without it, a command started outside a run in a worktree that conductor has
  registered shows `<repo>/<worktree>` there. When the worktree can't be looked up, the command runs
  with the plain label.

  | Started | Without `--label` | With `--label "Test the parser"` |
  |---|---|---|
  | Outside a run, in a registered worktree | `my-repo/fix-12-parser (bash, pid 8945)` | `Test the parser (bash, pid 8945)` |
  | Outside a run, anywhere else | `bash (pid 8945)` | `Test the parser (bash, pid 8945)` |
  | Inside a run | `ui-test.sh (alpha#41, ticket-to-pr at implement)` | `Test the parser (ui-test.sh, alpha#41, ticket-to-pr at implement)` |

  Everyone who can see the pool list sees the label, so **don't put a secret in it**. Control
  characters become spaces, spaces around it are dropped, and it is cut to 80 characters with `…`. An
  empty label, or one of only spaces, is refused before the command waits or runs.

Know these limits:

- **From an agent's tool call, start it in the background and follow its output.** The wait can last
  longer than the tool's time limit, which would end the command.
- **With the queue stopped,** a run suspended for the same pool stays in line, and a command behind it
  waits until the queue runs again. Use `--max-wait` where that matters.
- **A parent that kills sooner than 10 s.** `conductor pipeline verify` gives its commands 5 s after a
  SIGTERM. A command that ignores the signal can then outlive its wrapper on macOS and overlap with the
  next one, once the lease has run out. On Linux it ends with its wrapper.
- **`give_back_slot_after`.** When a workflow's agent steps are
  [assigned](#which-workflows-use-which-pool) to the pool that a command names, the command counts on
  the agent step's place, and [that setting](#giving-the-agent-slot-back-during-long-tool-calls) gives
  it back during a long tool call. Give such commands a pool of their own.

### The compute pool

Builds and test suites share the machine's CPUs. Several `cargo` verifies at once slowed every step
to about twice its usual time, so the pipeline base's CPU-heavy script steps take a place in the
`compute` pool (#4189): `quick-check` (#4367), `verify`, verify.wf's stage steps `verify-build`, `verify-lint`,
`verify-test` and `verify-device` (#4115), `analyze-lint`, `reanalyze-lint`, `precheck-tests` (kept
for runs started before 0.39.0), `acceptance-checks` (prepare-merge) and `fixed-checks`
(reverify-acceptance-fix), which run a PR's checks before the acceptance verification (#4364,
#4400), `approval-checks` (ci-at-approval) and `merged-checks` (merge-prepared), which run what CI
has no result for (#4617, only when the step sets `SPLIT = "run"`), merge-prepared's
`merged-build` and `merged-base-suites` (#4617), which build and test the merged head,
`merged-suites`, `synced-suites`, `fixed-suites` and `resolved-suites`. With the default 2
places, a third queued run that gets to a verify stage is suspended until one of the first two ends
its step.

- **The wait for CI is a step of its own.** `acceptance-checks`, `fixed-checks`, `approval-checks`
  and `merged-checks` never wait for CI: `wait-for-acceptance-checks`, `wait-for-fixed-checks`,
  `wait-for-approval-results` and `wait-for-merged-results` do that before them, in the
  [`external`](#the-external-pool) pool (#4400, #4617). When the wait leaves nothing to run, as it
  often does, the wait step ends the checks itself, with the same report, and the checks step is
  skipped, so no `compute` place is waited for. `merged-suites` and `fixed-suites` run only the
  device checks those steps leave. `merged-build` and `merged-base-suites` never wait.
- **Not in it:** the unsplit `approval-checks` and `merged-checks` of a pipeline base older than
  0.49.0, which set no `SPLIT`. They wait up to 30 minutes for CI in the same step, and would hold a
  place meanwhile, so a step of those names gets a default `compute` place only with
  `SPLIT = "run"`. A repo's `[resources]` entry for either still gives it that pool, on both shapes.
- **The size** is `[queue.pools] compute`, 2 when it isn't set; `conductor queue pool set compute <n>`
  changes it live.
- **Which pool wins.** A workflow file's own `resource` first, then the repo's `[step_pools]`, then
  these defaults. A repo whose device checks need the simulator sets `verify-device = "simulator"`
  in its `[step_pools]`, and its `verify-device` takes no `compute` place. A repo can also name `compute` for a step
  of its own.
- **Any repo's script step** with one of those names takes the place in a queued run, whether or not
  the repo pins the pipeline base.
- **Runs started outside the queue** take the `compute` place too, as they take a `[step_pools]` place
  ([Runs outside the queue in a pool](#runs-outside-the-queue-in-a-pool)), unless they are assigned
  to `none`.
- **A run created before the upgrade** keeps the definition it stored, and its resumes take no
  `compute` place.
- **Agents' tool calls,** such as the `cargo test` of `fix-verify`'s agent, take a place only when
  they run with [`conductor queue pool run compute --`](#a-pool-place-around-a-command).

### The external pool

A step that waits for GitHub's CI does no work on this machine. So that it doesn't look like one that
does, it takes a place in the built-in `external` pool (#4274). The pool has no limit: every step gets
a place at once, and nobody waits for one. It only shows who waits on what.

- **Which steps.** The pipeline base's checks waits: `wait-for-merged-checks`, `wait-for-ci-merged-checks` and
  `wait-for-refused-checks` (merge-prepared), `wait-for-pending-checks`,
  `wait-for-device-checks`, `wait-for-fix-checks`, `wait-for-note-fix-checks`,
  `wait-for-rereview-checks`, `wait-for-acceptance-checks`
  and `wait-for-criterion-checks` (prepare-merge), `wait-for-fixed-checks` and
  `wait-for-fixed-criterion-checks` (reverify-acceptance-fix), `wait-for-approval-checks`
  (ci-at-approval) and `wait-for-release-checks` (release), and the waits for CI's results
  `wait-for-acceptance-checks` (prepare-merge), `wait-for-fixed-checks` (reverify-acceptance-fix),
  `wait-for-approval-results` (ci-at-approval) and `wait-for-merged-results` (merge-prepared). These
  four wait for the CI results their checks step would use (#4400, #4617), after the waits for the
  required checks, and end at once when there is nothing to wait for. `wait-for-criterion-checks` and
  `wait-for-fixed-criterion-checks` wait for the checks an acceptance criterion depends on (#4521),
  after the acceptance agent, and end at once when no criterion does. A step that asks GitHub once, or retries a `gh` call, isn't one.
- **A repo's own steps.** `[step_pools]` can name the pool, for example `my-deploy-wait = "external"`,
  and can move one of the steps above to another pool. Which pool wins is as for
  [`compute`](#the-compute-pool).
- **What the lists show.** `queue pool list`, `conductor_queue_pool_list` and `GET /api/pools` have the
  pool with `external: true`, `unlimited: true` and `capacity: null`, and each holder with its step
  and since when it holds. The queue item reads `waiting on GitHub: <step>` in `queue status` and in
  `display.detail`, or `waiting on an outside source: <step>` for a repo's own step. A step past its
  usual time shows its [slow or stalled](#slow-and-stalled-steps) notice instead. Either is followed by
  the progress the script reported, if any.
- **No size, and no workflow.** `queue pool set`, `queue pool reset`, `[queue.pools]` and
  `queue pool assign` refuse it. An agent step in a pool with no limit would never wait its turn.
- **The time is recorded** as an `external` wait of the run (`workflow_run_waits`), which the run's
  working time leaves out.
- **Runs started outside the queue** take the `external` place too, as they take a `[step_pools]` place,
  unless they are assigned to `none`. The `release` workflow is such a run: its
  `wait-for-release-checks` is in the pool.
- **A run created before the upgrade** keeps the definition it stored, and takes no `external` place.

### Who gets the next place

When several runs wait for the same pool, the next free place goes to the one whose ticket is closest
to merging (#4227), in every pool: `agent`, `compute`, `check`, a repo's own. A merge frees its lane,
moves the base of every approved PR and ends a milestone sooner, so it is worth more than a ticket
that is starting. Each waiter has the rank of its item's stage, lower first:

| Key | Rank | Who |
|---|---|---|
| `merge` | 0 | the merge phase: `verify-and-merge`, or `merge-prepared` |
| `prepare` | 1 | `prepare-merge` |
| `review` | 2 | a ticket run once its PR is open, and `iterate-pr` |
| `implement` | 3 | a ticket run before its PR, and ready checks |

- **Two kinds of waiter go first.** A run started outside the queue, because a person waits for it
  ([Runs outside the queue in a pool](#runs-outside-the-queue-in-a-pool)), and a run answered at a
  gate that waits for the place it gave back there. The ranks order everything after them.
- **The device suites of a base branch go last** (#4491): their run waits in its pool behind every
  other waiter, also those that join later. `queue pool list` shows its key as `branch-suites`.
- **Within a rank, the queue's order.** A waiter's priority is `rank << 32 | position`, so the rank
  decides and then the item's position (a position past 2³² − 1 counts as that). Waiters of the same
  priority go in the order in which they started to wait.
- **An open PR.** A ticket run counts as `review` from the poll after its `push-and-pr` step
  completed, or when its item already has a PR (a retry after the PR was opened). A pipeline that
  names that step otherwise ranks its ticket runs as `implement` until they end.
- **Re-ranked on each poll.** The runner asks again for each waiter at every poll, and changes its
  priority only when the answer changed. So a run whose PR opens while it waits moves up, and a
  `queue move` counts. A command that waits with
  [`queue pool run`](#a-pool-place-around-a-command) keeps the priority it started with.
- **A long wait moves up one rank.** A waiter that has waited longer than `max_wait` (30 minutes by
  default) gets the rank one lower than its stage's, never below 0. It moves up once, however long it
  waits. `max_wait = "0"` turns that off.
- **A holder is never preempted.** The ranks only order the waiters: a run with a place keeps it
  until its step ends.

The ranks and `max_wait` can be set in `~/.conductor/config.toml`, for every repo under
`[queue.priority]` and for one under `[repos.<slug>.queue.priority]`:

```toml
[queue.priority]
merge = 0
prepare = 1
review = 2
implement = 3
max_wait = "30m"   # "0" turns the move-up off

[repos.my-repo.queue.priority]
review = 1         # only this key; the others come from [queue.priority]
```

Each key of a repo's table overrides that key only. A key set in neither table has the default
above. A rank is a whole number 0-9, and `max_wait` is `"0"` or a whole number with `s`, `m` or `h`.
An unknown key, a rank outside 0-9 or a `max_wait` that can't be read is an error in the config that
names the table and the key, so every `conductor` command reports it until it is fixed. The runner
reads the tables when it starts.

`conductor queue pool list` shows where each waiter stands: `waits: alpha#7 (ticket-to-pr) at verify
since …, rank 3 (implement)`, `…, outside` or `…, gate`. The rank is the one the waiter has now,
after any move-up, and the key its stage, so an `implement` waiter that waited long shows
`rank 2 (implement)`. `--json` and `conductor_queue_pool_list` have it in `waiter_ranks`: each with
`pool`, `holder`, `priority`, `rank` (null for `outside` and `gate`) and `key`. Tests:
`conductor-core/src/queue/runkon/host_tests/acceptance/priority.rs`.

### Giving the agent slot back during long tool calls

An agent step holds its slot for the whole step, also while its agent only waits for a tool call,
such as a UI test suite that runs for many minutes. No model works then, and other tickets wait for
the slot. A repo can let such a step give its slot back while it waits (#4152). It is off by default:

```toml
# .conductor/pipeline.toml
[queue]
give_back_slot_after = "2m"
```

- **The value** is a whole number and a unit, `s`, `m` or `h` (`"90s"`, `"2m"`, `"1h"`), at least
  `10s`. Anything else is refused like any other `pipeline.toml` error, and a new run doesn't start.
- **Which file.** The worktree's `pipeline.toml` when it has one, else the repo's, as for
  [`[step_pools]`](#a-pool-for-a-repos-own-step). It is read each time a run starts or is resumed,
  so a change counts from the next resume. A file that can't be read then is logged as a warning,
  and that run keeps its slot during tool calls.
- **What counts as long.** The slot goes back while every open tool call of the step's agent has
  run longer than the setting, and none of them runs a subagent (a `Task` or `Agent` call counts as
  working). The run takes the slot back the moment that stops being true: a call ends, or a new
  one starts.
- **Which slot.** Only the place a run holds itself for one agent: that of an agent `call` step, in
  the pool the step needs. A `parallel` block's place, a parent's place that a child run uses, and
  the gate place are never given back, nor any place for a script.
- **Two agents at once.** While the slot is away, the pool may grant it to the next run. When the
  first run's call ends, it takes its slot back at once, even when the pool is full, so that its
  agent never waits. For a while then more agents work than the pool's size; the pool grants no one
  else until it is back under its size.
- **Every run of the repo that takes places** gets it: new runs, child runs (which keep their
  parent's setting) and resumed runs, and [runs outside the queue](#runs-outside-the-queue-in-a-pool)
  in a pool too.
- It needs **conductor 0.37.0** or later: older binaries refuse a `pipeline.toml` with this key, so
  upgrade every installed binary before committing it. No base script reads it.

## Resuming a queue item's run

`conductor workflow resume`, `conductor_resume_run`, the TUI and the API resume a run that isn't in
the queue themselves. The current run of a queue item is the queue runner's (#4149): asking to resume
it, or a child run of it, is the same as `conductor queue retry <ticket>` with a resume.

- **The item has to be failed and offer a resume.** Then the runner resumes the run in its turn, from
  the step given or else the one that failed. Without a runner it waits until one starts.
- **Otherwise it is refused,** and so is a model, `--restart` or `--force`. The refusal names the
  item. `conductor queue status` shows what it waits for, and `conductor queue retry` what it offers.
- **A run that waits for a usage reset** leaves its item `running`, so it is refused too. The refusal
  gives the reset time, whether the run resumes by itself, and the commands below with the run and
  the ticket filled in.

**To resume such a run early,** for example after switching accounts (#4361):

1. `conductor workflow cancel <run>` ends the wait. The item's ticket run stays `failed`, at the step
   that hit the limit. (Any other run that waits for a reset ends `cancelled`.)
2. At the queue runner's next poll the item becomes failed, and offers a resume from that step.
3. `conductor queue retry <ticket> --from-step <step>` resumes the run there and keeps the finished
   steps. `conductor queue retry <ticket>` without a step resumes from the recommended step too;
   `--start-over` starts the ticket over.

- **A merge runs again instead.** A failed `prepare-merge`, `merge-prepared` or `verify-and-merge` run
  is never resumed. The cancel ends it `cancelled`, the item fails in the merge, and
  `conductor queue retry <ticket>`, without a step, starts a new merge run.
- **The resume still passes the usage check.** While the last reading shows a full window, the runner
  holds it. `conductor queue run` clears a hold, so that it is checked again
  ([Admission holds](#admission-holds)).

## After a restart

A run whose engine died, in a reboot or a crash, is resumed by the queue runner, and by nothing
else: the TUI and the API server don't resume runs any more (#4021). Start the runner after a reboot
(`conductor queue run`), or let its launchd agent start it at login
([Start the runner after a reboot](#start-the-runner-after-a-reboot)). Until then a dead run stays as it is, `running` or `waiting`;
`conductor workflow wait` reports it as stalled, and `conductor workflow resume` resumes it by hand
once its lease has run out, unless it is a queue item's run
([Resuming a queue item's run](#resuming-a-queue-items-run)).

- **Runs started outside the queue** are resumed too, while the runner runs. Their agent steps take
  places only in the pool they started with, if any, and their script steps in the pools their
  stored definition names. After a reboot the API server and `conductor workflow wait`
  see to it that one that waited for a place goes on, also without the queue's runner.
- **When.** Once the leases of the run and of its child runs have run out, so one death is one resume.
- **A check the shutdown stopped** (#4767). A step ended by SIGTERM, SIGINT or SIGHUP, or by a
  script's exit 143, 130 or 129, is recorded only after a wait (runkon#527). When the shutdown stops
  the engine in that wait, the step stays `running`, and the runner resumes the run from it: the
  check runs again, and no fix step starts for it. The pipeline's check scripts (`verify.sh`,
  `acceptance-checks.sh`, `quick-check.sh` and `merged-suites.sh`) exit 143 with no result when a
  signal stopped their command, never `has_failures` or `suites_failed`, and so must a repo's own
  ([pipeline/README.md](../pipeline/README.md#the-verify-scripts-contract)). A person's cancel
  (`conductor workflow cancel`) is recorded at once and never resumed.
- **How often.** At most `[general] auto_resume_limit` times (3 by default). After that the run is
  failed and its item parked with `interrupted: run <id> died after <n> resumes`. With `0` a run
  that died at a step is failed at once. A resume whose process doesn't start counts as well.
- **A run that waited for a person is resumed at the same gate,** which keeps its step ID, so an
  answer still fits. Such a restart doesn't count towards the limit. The item stays `gated` (or
  `merging`) and takes no slot meanwhile.
- **The gate's timeout goes on** while no engine runs (72 hours for `verify-and-merge`). A gate whose
  time ran out meanwhile isn't asked again: the resumed run ends by the gate's `on_timeout` rule, and
  the item fails.
- **An answer given while the engine was dead counts,** an approval and a rejection alike.
- **A ticket check** is resumed like any run. A ticket's verdict is stored, so a restart never checks
  a ticket again that didn't change.
- **Not resumed:** a run that failed, stopped or was cancelled, one that a person is asked to retry,
  and one that waits for a usage-limit reset (its own waiter resumes it).

There is no new admission check: the run was admitted when it started.

### Start the runner after a reboot

On macOS the runner can be a launchd user agent, `com.devinrosen.conductor-queue`, as the API server
is with `conductor server install` (#4597). It then starts at every login, without a command.

| Command | What it does |
|---|---|
| `conductor queue service install` | Writes `~/Library/LaunchAgents/com.devinrosen.conductor-queue.plist` and starts the agent, which runs `conductor queue run --foreground` with the installed conductor's full path. Run again, it replaces the installed one. |
| `conductor queue service uninstall` | Stops the runner as `queue stop` does, waits for it to exit and removes the agent. Without one it says so and exits 0. |
| `conductor queue service status` | Installed or not, running or not, its pid, build, whether that build is older than the installed conductor, and the log's path. `--json` too. |

- **At login, and after a crash.** The agent starts at login. launchd starts it again when it
  exits with an error, and not when it exits with 0, which is what `queue stop` and a runner that
  finds another one running do. So after `queue stop` the runner stays down until `queue run` or
  the next login. A pause is stored: a paused queue is still paused after a reboot.
- **`queue run` starts the agent** when it is installed for the database `queue run` uses,
  instead of a detached process, so there is one way for the runner to run, on the installed
  build. `finish.sh` and `upgrade-remote.sh`, which use `queue stop` and `queue run`, start the new
  build that way. A scratch `CONDUCTOR_HOME` or `CONDUCTOR_DB_PATH` gets a detached runner of its
  own, as does everyone without the agent. `conductor_queue_run` does the same.
- **A runner already going.** `install` asks a running runner to stop, the agent's own or a detached
  one, waits up to 120 seconds for it to exit, and then starts the agent. Runs under way go on.
  When it doesn't exit, `install` fails, names its pid and leaves no agent behind. `uninstall`
  waits the same way, and when the runner doesn't exit it fails and leaves the agent installed.
- **Runs outlive the runner.** Each run has a session and process group of its own, and the agent
  sets `AbandonProcessGroup`, so launchd ends none of the runs when it stops or restarts the
  runner.
- **A login without network yet.** A start that fails because `gh` or the network does counts as no
  failed start: the runner tries it again at its next poll, and parks no item for it. A lookup
  that fails is tried again at the next poll too.
- **The environment.** As for the server's agent: a stored `PATH`, `CONDUCTOR_HOME` when it is set,
  and no other variable, never a token or key. A `CONDUCTOR_DB_PATH` of the caller isn't stored,
  and `install` warns about it.
- **The log** is `~/.conductor/logs/queue-runner.log`, as for a detached runner, moved to `.1` at
  the start when it is over 10 MB.
- **Before deleting a conductor home,** run `conductor queue service uninstall`: launchd starts the
  runner again after an exit with an error, such as the exit 77 of a runner whose database is
  gone, and the new runner would make the home again.
- **Other systems.** The three commands exit 34 with a message that they need launchd. A systemd
  unit set up by hand that runs `conductor queue run --foreground` keeps working, with
  `Restart=on-failure` for the same rule.

`status --json` has the fields of `conductor server status --json` that fit a runner, with the same
names. It exits 0 in every state:

| State | `installed` | `loaded` | `running` | `pid`, `build`, `stale_reason` | `program` | `stale` |
|---|---|---|---|---|---|---|
| Not installed | false | false | false | `null` | `null` | false |
| Installed and stopped | true | true | false | `null` | its path | false |
| Running on the installed build | true | true | true | set, but `stale_reason` is `null` | its path | false |
| Running on an older build | true | true | true | set | its path | true |

`plist` and `log` are always set, and `loaded_from` is there when an agent with the same name was
loaded from another file, which conductor leaves alone. A runner started without the agent isn't
the agent's: `running` is false, and the text form adds `A runner started without the agent is
running (pid N)`. `conductor queue status` shows that runner, as before.

## When the database is gone

SQLite goes on working on a database file that was deleted, or that another file replaced at its
path, without an error. A runner whose home was removed would otherwise go on polling a file nobody
sees, for good (#4701). So the runner ends itself:

- **What is compared.** When the process opens its first connection, it notes the file at the
  path: its device and inode. Later connections open the path again, so one look covers them all.
- **When.** Right before each poll, so once every `[queue] poll_secs` at most.
- **Two looks.** A look fails when the path is missing, can't be read, or leads to another file.
  After one failed look the runner skips that poll, which could open the path again and make a new
  database there, and looks again at the next. When the file is back, nothing changed. After a
  second failed look in a row it ends: it touches no run, waits for no base check, keeps its lease
  and starts no `queue serve-outside`, so it writes nothing to a database that is new at the path.
- **The line and the exit code.** It writes one line in its log
  (`~/.conductor/logs/queue-runner.log` for the detached runner) and on stderr, and exits with
  code 77:

  ```
  the database /home/me/.conductor/conductor.db is gone: queue runner (pid 4711) ends. Start it again with `conductor queue run`
  the database /home/me/.conductor/conductor.db was replaced by another file: queue runner (pid 4711) ends. Start it again with `conductor queue run`
  ```

- **A restored backup** ends the runner too: it would otherwise go on with the old file. Start it
  again with `conductor queue run`.
- **`queue serve-outside`** ([Runs outside the queue in a pool](#runs-outside-the-queue-in-a-pool))
  looks the same way before each poll, opens nothing after a failed look, and ends with the same
  exit code 77. Its line ends after "ends.", since conductor starts it again when it is needed:
  `the database … is gone: queue serve-outside (pid 4713) ends.`
- **The API server** does the same every 30 seconds
  ([Run it as a service](user-guides/getting-started-web.md#run-it-as-a-service)).

## Merging

An `approved` item's PR is prepared by `prepare-merge` and then merged by `merge-prepared`
([docs](workflow/verify-and-merge.md)), so nobody merges PRs by hand and the dependents that
waited on the merge get going. Only the merge takes the merge lane: see
[Preparing off the merge lane](#preparing-off-the-merge-lane). A repo whose pipeline base has no
`merge-prepared` (before 0.38.0) merges with `verify-and-merge` in one run, which holds the lane
throughout; the rules below are the same for it, with `approved` in place of `prepared`.

- **One at a time per repo and base.** The runner starts the first `prepared` item in queue order of
  each repo and base whose merge isn't held (`queue hold`), and the next one once it ended, so each
  merge sees the base the previous one left. Merges into different repos or bases run side by side.
  Merges are outside `max_concurrent`: one neither counts toward it nor waits for a free slot. A merge
  that waits for a person lets others pass: see
  [A merge that waits at a gate](#a-merge-that-waits-at-a-gate).
- **Ready items for the same base wait.** A `ready` item doesn't start while another item with
  the same repo and base is `approved`, `preparing`, `prepared` or `merging`, wherever the two
  are in the queue (one gated during prepare holds nothing while it waits for a person): its
  worktree would be cut from a base that lacks that PR (#3806). It stays `ready`, and
  `queue status` names the merge it waits for. Items for another repo or base still start. The
  hold ends when the merge finishes or fails (or needs a sign-off), and returns when a retry or
  `queue approve` makes the item `approved` again. It also ends while the merge waits for a
  person at a gate, and returns with the answer. A merge waiting for a usage-limit resume keeps
  holding. The short wait after another item's ticket run ends (`alpha#5's run just ended`)
  lasts until the runner records that end, one poll, and never holds a start while that item's
  merge is being prepared or waits at a gate (#4593). The hold is for an item that starts from
  the beginning: one that never ran, or one retried with `--start-over`. Items already running
  are left alone, and so is a retry that continues its run, a plain `queue retry` that goes on
  where the run paused or a `--from-step` resume (#4792): it has its worktree already, and it
  waits neither for the merge nor for that short wait. Like an item that never stopped, it gets
  the new base when its own merge is prepared, and once `approved`, it doesn't prepare while its
  PR conflicts with that of an item ahead of it (see
  [Preparing off the merge lane](#preparing-off-the-merge-lane), #4587). Its other waits stay:
  a free slot, usage, disk, the queue's pause, `--after` and a broken base. While it waits,
  its label is `Ready to continue` instead of `Ready to start`. A repo with
  `start_during_merges = true` has no such hold: see
  [Starting while a merge is pending](#starting-while-a-merge-is-pending).
- **Admission.** The `prepare-merge` launch (or a one-run `verify-and-merge`) goes through the
  same usage admission check as a start (the workflow runs agents), with the same limits. It is
  checked even while a refused ticket run holds starts: a merge is much smaller and often still
  fits (#3875). A refused one holds merges and ticket runs until the window resets, and the item
  stays `approved`. `merge-prepared` runs no agents and starts with no usage check.

### Cleaning up after a merge

When an item is `merged`, by the queue or outside it, the runner removes its worktree: the folder,
the local branch and the remote branch (#4352). It needs neither the API server nor the TUI for
that. The rules are those of `conductor worktree cleanup`: only a worktree whose PR merged, with
nothing in it that isn't in the PR, and with no live run.

- **On a thread of its own,** one worktree at a time. A slow cleanup delays no poll and no start.
- **Tried again** after 30 seconds, at most 10 times, when it failed, when a run is still live in the
  worktree, or when GitHub doesn't show the merge yet. After that the runner logs a warning and
  leaves the worktree to the API server's cleanup, which runs every 30 seconds.
- **Not tried again** when the worktree has uncommitted changes or commits that aren't in the PR. It
  stays, and `conductor worktree leftovers` lists it with the reason.
- **Never the item's problem.** A failed cleanup is only in the runner's log. The item stays
  `merged`, and `queue status` shows no error.
- **Not stored.** What a stopped runner hadn't cleaned is left to the API server, the TUI or
  `conductor worktree cleanup`.

`[general] auto_cleanup_merged_branches = false` turns it off. The runner reads its config when it
starts, so restart it after a change.

Several programs can clean up at once: a lock per repo, in `locks/` beside the database, makes sure
that each worktree is removed once.

### Preparing off the merge lane

Since #4217 the queue runs the two halves of the merge as separate runs:

| State | What it means |
|---|---|
| `approved` | the ticket run ended with an approved review; it waits to start `prepare-merge` |
| `preparing` | a `prepare-merge` run gets the PR ready to merge (`prepare_run_id`) |
| `gated` | a person gate in `prepare-merge`; it holds no merge lane while it waits |
| `prepared` | no run is live; the PR waits for its turn in the merge lane |
| `merging` | a `merge-prepared` run (`merge_run_id`) holds `merge:<repo>/<base>` |
| `merged` | the PR merged |

- **Prepare starts unless it conflicts with a PR ahead.** An approved item starts `prepare-merge`
  without waiting for the lane, unless its PR conflicts with the PR of an item ahead of it (#4587):
  that preparation would be thrown away when the other PR merges and `merge-prepared` finds the
  conflict. It takes an `agent` place only for each agent step, and its heavy script steps a
  [`compute`](#the-compute-pool) place, so approved items prepare side by side, up to
  `max_concurrent` agents at a time. `GET /api/pools` lists a preparing run under `agent` and
  `compute` only.
  - **Ahead** is another item with the same repo and base that is `preparing`, `prepared` or
    `merging`, wherever it is in the queue, or `approved` with a lower position.
  - **Never ahead**, so nothing waits for it: an item `gated` for a person (during prepare or at
    a gate of its merge), one whose merge is held (`queue hold --after`, a `[[queue.hold_merge]]`
    or `[[queue.finish_on_approve]]` rule), and one that is failed, parked, cancelled or closed.
    Items on another repo or base never wait for each other.
  - **The trial merge** is `git merge-tree --write-tree <head> <other head>` in the repo's
    registered checkout, where a PR's head is the commit of its worktree's branch. It changes no
    worktree or branch, builds nothing and runs no agent. A conflict keeps the item `approved`
    until that item has merged or is no longer ahead. Of three items that all conflict, each
    prepares after the one before it in queue order.
  - **Remembered per pair of heads** in the runner's memory, so a poll with unchanged heads runs
    no `git merge-tree`; a new commit on either PR is tried again. A restarted runner tries again.
  - **An error prepares as before.** A missing head, a git older than 2.38 or another failure of
    the trial is logged once per pair of heads (once per item for a missing head) and holds
    nothing.
  - **The wait shows** in `queue status`, its `--json`, `conductor_queue_status` and
    `GET /api/queue`, through `waiting_for_merge`, which names the item it waits for:
    `waiting for #N to merge (conflicts with it)`. Only an `approved` item that waits for this
    reason has it; a `ready` or `merging` one has it for the reasons above, so the state tells
    them apart, and its `state` can be `preparing` or `prepared` too.
  - A `preparing` item is never stopped, also when an item ahead of it turns out to conflict.
    There is no setting to turn the check off. PRs that merge cleanly but break each other's build
    or tests are still caught by the base check and `merge-prepared`.
- **The lane.** In queue order, the first `prepared` item on a repo and base takes
  `merge:<repo>/<base>` and runs `merge-prepared`, which brings the base in, verifies only if it
  moved and merges. Answered `merging` items keep their priority
  ([A merge that waits at a gate](#a-merge-that-waits-at-a-gate)).
- **Prepare again.** A `merge-prepared` run that completes with the `prepare_again` marker of its
  `prepared-outcome` step (the base moved and something failed, a required check failed or didn't
  finish after a refused merge, or the PR isn't prepared) sends
  the item back to `approved`, and it starts a new `prepare-merge` run: nothing failed, the item
  is never parked, and no person is asked. A real failure of either run parks the item, and
  `queue retry` prepares it again. A preparation that its PR started to conflict during ends
  without a record (prepare-merge 1.15.0, #4628), and the item is sent back by itself with the
  kind `conflict`, counted toward the limit below
  ([how](workflow/verify-and-merge.md#a-pr-that-starts-to-conflict-during-the-preparation)).
  - **What the next run is told** (#4351). The item keeps a record of each send-back. The new
    `prepare-merge` run gets them all in its `sent_back` input, so its agents know which files
    conflicted and which checks failed
    ([the input](workflow/verify-and-merge.md#why-a-pr-is-prepared-again)). A workflow that
    doesn't declare the input (`prepare-merge` older than 1.9.0) starts without it.
  - **The limit.** A PR is sent back at most 3 times in a row (`MAX_SEND_BACKS_TO_PREPARE`),
    because each preparation runs agents. The next time, the item fails from the merge for a
    person, with the last reason followed by `; it was sent back 3 times in a row, so look at the
    PR, then retry it to prepare it again`. Send-backs by a base check count too. A person's
    `queue retry` starts the count over and keeps the records; the runner's own retry after a
    GitHub outage doesn't start it over.
  - **In `queue status`.** An unfinished item that was sent back has a line under its row: `Sent
    back to prepare 2 times, last 2026-12-24 14:03: <reason>`. In `--json`,
    `conductor_queue_status` and `GET /api/queue` it has `send_backs`, oldest first: `from`, `to`,
    `run_id` (`null` for a base check), `at`, `kind`, `text`, `files` and `checks`. The field is
    absent when there are none. `kind` is `conflict`, `failed_after_base`, `checks_failed`,
    `head_moved`, `not_prepared` or `base_check_failed`.
- **Kept current.** A `prepared` item gets each later change of its base merged in, built and
  pushed, and a conflict or failed build sends it back to prepare, also with no person
  ([Bringing the new base into the next PRs](#bringing-the-new-base-into-the-next-prs)).
- **Holds.** An item a `[[queue.hold_merge]]` or `[[queue.finish_on_approve]]` rule matches
  doesn't prepare either. One with
  `queue hold --after` still prepares; only its merge waits. A `merging` item can't be held.
- **Older items and repos.** An item queued before 0.40.0 that is `approved` moves into the
  `prepare` phase at the runner's next poll. A repo whose pipeline base has no `merge-prepared`
  skips `prepare` and goes from `approved` to `merging` with `verify-and-merge`.
- **Unknown states.** A client that meets a `state` it doesn't know (one added after it was
  written) shows it as running, as the iPhone app does.

### Starting while a merge is pending

With several approved PRs on one base, the hold above makes new starts wait for the whole merge
line, while agent places sit free. A repo can opt out of it (#4188) in `~/.conductor/config.toml`:

```toml
[repos.my-repo]
start_during_merges = true  # default: off
```

- **What happens.** A `ready` item starts while another item with its repo and base is `approved`
  or `merging`, and `queue status` shows no `waiting for #N to merge` for it. Its worktree is cut
  from the base as it is. Before verify, `ticket-to-pr` fetches `origin/<base>` and
  merges it in (`merge-base-before-verify`), without waiting for the merges still pending. A
  conflict is aborted and logged with the conflicting files, and the run goes on with the older
  base: starting early never adds a stop. Once the item is `approved`,
  [Bringing the new base into the next PRs](#bringing-the-new-base-into-the-next-prs) brings in each
  later merge, and `verify-and-merge` brings in and resolves whatever is left.
- **Which runs.** The runner passes the `merge_base_before_verify` input to a ticket run whose
  workflow declares it, and to no other. The pipeline base's `ticket-to-pr` does. A repo on an older
  base, or with a ticket workflow of its own that lacks the input, still starts early, but its verify
  runs on the base its worktree was cut from.
- **The trade-off.** An earlier start against a small chance of a base conflict, which
  `verify-and-merge` then resolves, and a verify that may run without the newest merges (the build
  after each merge and `verify-and-merge` catch that later). The merge step is skipped when the
  worktree has uncommitted tracked changes or the fetch fails; the run goes on either way.
- **Unchanged.** Merges still run one at a time per repo and base, and a `merging` item whose gate
  was answered still waits its turn. With the setting off, nothing changes.

### Bringing the new base into the next PRs

Two PRs on the same base can each pass on their own and break together: one removes a helper the
other's tests call. GitHub's mergeability check compiles nothing. So after a merge into a base,
the runner checks the other PRs on that base before their turn (#3934).

- **When.** After every merge into a base that the queue sees: its own `verify-and-merge` or
  `merge-prepared` completing, and an item's PR merged outside the queue (noticed at most once a
  minute). Also when the base changes outside the queue, by a direct push or a PR merged by hand
  that isn't queued (#4218): about once a minute the runner runs one `git ls-remote origin <base>`
  from the repo's registered checkout for each repo and base that has `prepared` items (one call
  per base, not per PR), and a head that moved since the last call queues the same checks. The
  first call for a base only records its head. A call that fails is reported as the runner's error
  and checks nothing.
- **Which items.** Every other `approved` or `prepared` item on the same repo and base, in queue
  order. Not an item held for a person to merge (`[[queue.hold_merge]]`), one with a live merge
  run, or one with no worktree; not a gated, failed or waiting item; and not one whose base its own
  `prepare-merge` run brings in (see below).
- **What.** In the item's worktree: fetch `origin/<base>` and the PR branch, merge the base in
  (`git merge --no-edit`), run the build, and push the merge to the PR's branch. Nothing is done
  when the branch already has the base. The check skips an item whose worktree has uncommitted
  changes or a head that differs from the PR's, and leaves it to `verify-and-merge`.
- **The build** comes from the worktree's `.conductor/verify.toml`, read after the merge:

  | `verify.toml` | The build |
  |---|---|
  | none | none: the merge is pushed when it is clean |
  | `[commands]` with a `build` | `bash -c "<build>"` from the worktree root |
  | `[commands]` with no `build` | none |
  | no `[commands]` (cargo mode) | `[prebuild]` as `verify.sh` runs it, then `cargo test --workspace --no-run`, with `[features]` as `--features <crate>/<feature>` |

  Only the build: test code that calls something the base removed fails it, and it costs a
  fraction of a test run. `verify-and-merge` still runs everything at the item's turn. The log
  is `queue-base-check.log` in the worktree's git directory. There is no time limit: a cold
  `target/` takes a while, and only that base's merges wait meanwhile.
- **A conflict or a failed build** resets the merge (nothing is pushed). The check tells the two
  apart: a conflict comes with its files, a failed build with its first compiler errors.
  - A `prepared` item goes back to `approved` and then `preparing`, with a new `prepare-merge`
    run, which resolves the conflict or fixes the build. No person is asked and nothing is
    parked; the runner logs `<label> goes back to prepare: after a merge into <base>: …`. The
    send-backs are recorded and count with those of `merge-prepared`: after 3 in a row the next
    failed check fails the item from the merge for a person, until a `queue retry` starts the
    count over ([Prepare again](#preparing-off-the-merge-lane)).
  - **A conflict** on any other item (`approved`, not yet preparing) doesn't fail it (#4143). The
    runner marks the item with the conflicting files (runkon's base-conflict mark) and leaves it
    in its place: no park, no notice, no person. Its dependents wait, because it hasn't merged.
    At its turn its merge run (`verify-and-merge`, or `prepare-merge` in a repo with
    `merge-prepared`) resolves the conflict as for any
    [conflict at the start](workflow/verify-and-merge.md#a-conflict-at-the-start): the
    `resolve-base-merge` agent, a push, a review of the result, the checks, then the merge. The
    runner logs `<label>: after a merge into <base>: merging origin/<base> conflicts in a.rs; its
    merge run resolves it at its turn`. While the item waits, `queue status` shows it as:

    | `queue status` | |
    |---|---|
    | STATE | `approved` |
    | `wait` | `{"resource": {"kind": "base_conflict", "files": ["a.rs"]}}` |
    | `needs_person` | false, with no `person_request` |
    | `display` | stage `approved`, icon `clock` |
    | WAITS ON | `base conflict in a.rs: resolved at its turn` |

    The mark goes when that merge run ends, whatever its end, or when a later base check merges
    the base cleanly. A person is asked only when the run fails: the agent can't resolve the
    conflict, the review of the result has a blocking finding, or a check fails. The item then
    fails from the merge with the run's reason, followed by
    `; before its turn, merging origin/<base> conflicted in a.rs`. A person's `queue retry`
    drops the mark with the park; any other command keeps it.
  - **A failed build** on any other item (`approved`, not yet preparing) fails it from the merge,
    with the first compiler errors, before its turn, as before:
    ``after a merge into <base>: the build (`<command>`) fails after merging origin/<base>: …``.
    Its dependents wait, and `queue retry` runs its `prepare-merge` (or `verify-and-merge`),
    which tries one fix.
  - **No retry loop.** An item sent back to prepare, by a check or by `merge-prepared`, or
    retried from a park in the merge lane into `prepare`, isn't checked or failed by any base
    check until its `prepare-merge` run completes: the conflict is that run's to resolve, also when
    another PR on the base merges first. Once it is `prepared` again, the checks cover it again.
- **Passed:** the PR is current and the item keeps its place; a `prepared` item stays
  `prepared`. At its turn `check-pr-ready.sh`
  sees a head that differs from the review only by a base merge, and `verify-and-merge`
  re-reviews it as for any base merge. A sign-off given before the pushed merge still covers it.
- **Limits.** One check at a time, on a thread of the runner. No agent call, no usage
  admission, no `max_concurrent` slot. A check starts only while no merge into its repo and base
  runs, and no new merge starts anywhere while a check runs; the base's next merge also waits until
  all its checks are done. A merge whose gate a person answers during a check continues alongside it.
  When that merge completes, its base's items are checked again, including the one being checked.
- **A check that can't run** (the fetch, the build's launch or the push fails) parks nothing.
  The runner reports it as its error (`queue status`), and `verify-and-merge` brings the base in
  at the item's turn. A dirty worktree, or a head that differs from the PR's, is skipped
  quietly. If an unpushed merge can't be reset, the item fails from the merge.
- **In memory.** The pending checks, and the head of each base last read from `origin`, live in
  the runner. A restart drops them (the item's `verify-and-merge` or `merge-prepared` still
  brings the base in), and the first `ls-remote` after it only records the heads. A base with no
  `prepared` item left is forgotten, and so is the head of a base the queue merged into: its
  checks fetch the new base already. `queue stop` waits for the check in flight, so no unpushed
  merge is left in a worktree.

### Merges held for a person

A repo can say which PRs a person merges, not the queue: `[[queue.hold_merge]]` rules in its
`.conductor/pipeline.toml`, read from the registered checkout
([pipeline README](../pipeline/README.md#prs-a-person-merges-queue-hold_merge), #3920). When an
item's ticket run finishes with an approved review and the item matches a rule, it is parked as
`held`, with the rule's reason, instead of going to `approved`. No `verify-and-merge` run starts and
the queue pushes nothing to its branch. An item that is already `approved` is held the same way
before its merge launches.

- A held item needs no person: no notification, no needs-you entry, `needs_person` is false. Its
  STATE is `held`; the JSON `state` is `parked`, with `parked_from` `merge` and a `parked_reason`
  that starts with `held for a person to merge: `.
- It doesn't hold the `ready` items for its base, and it is no root of the dependency parks: its
  dependents stay `pending`, and WAITS ON names its PR's merge.
- Each poll asks GitHub about its PR, like any merge park ([what the runner does each poll](#what-the-runner-does-each-poll)).
  Merged: the item is `merged` and its dependents go on. Closed without merging: the item is
  parked as failed, which notifies and parks its dependents.
- `queue retry` and `queue approve` refuse it; `queue remove` takes it out.
- A rule that can't be read parks the item as a failed merge instead; fix `pipeline.toml`, then
  `queue retry` it.

### Device suites on the base branch

A repo whose device suites (verify's `device` stage: simulators, emulators, hardware) take too long
to run for every ticket can run them on the base branch instead, after every N merges the queue
makes into it (#4491). `[queue.branch_suites]` in its `.conductor/pipeline.toml`, read from the
registered checkout at each decision, turns it on
([pipeline README](../pipeline/README.md#device-suites-on-the-base-branch-queuebranch_suites)):

```toml
[queue.branch_suites]
merges_between_runs = 5      # a whole number, 1 or more
base_branch = "release/*"    # a glob over the base branch
```

A repo whose release runs the device suites anyway says so instead of a number it never reaches
(#4594, conductor 0.49.0):

```toml
[queue.branch_suites]
runs_only_at_release = true  # instead of merges_between_runs; the two exclude each other
base_branch = "release/*"
```

- **Runs only at the release.** The queue then never starts a run by itself: no number of merges
  does, and neither does the next merge after `--accept`. It still counts the merges, so the status
  shows what the suites haven't seen and the next run gets the right base. A merge may still leave
  the device suites to the base branch (below), and `--run` still starts a run, on the base's
  newest commit, as a second attempt. The merge's note says the suites run on the base branch at
  the repo's release, with no number, and `queue status` and `queue branch-suites` show the
  setting as `only at the release (base_branch = "…")`, with `runs_only_at_release` in the JSON.
  `runs_only_at_release = false` is the same as leaving it out, and needs `merges_between_runs`.

- **Counting.** Each merge the queue makes into a base the glob matches is counted, once per item,
  in the database, so a restart keeps the count. Merges into two bases are counted separately. A
  merge made outside the queue isn't counted. Changing `merges_between_runs` takes effect at the next
  decision, without a restart: with two merges counted, lowering it from 5 to 2 starts a run at the
  next poll. Without the table, or for a base it doesn't match, nothing is counted and nothing runs.
- **The run.** When the count reaches the setting, the runner starts the base workflow
  `branch-suites` outside the queue, in a worktree of its own (`test-branch-suites-<base>`) reset to
  the base's newest commit. Its one step, `verify-device`, runs verify's device stage with the last
  good commit as `FEATURE_BASE_BRANCH`, so only the device checks whose `[[test_when]] paths` match
  the changes since that commit run, and `[commands] device` always runs. With no good commit yet,
  the base is the commit before the first counted PR's merge, else every device check runs. The run
  takes the place of `[step_pools] verify-device` in its pool, behind every other waiter (see
  [Who gets the next place](#who-gets-the-next-place)). The queue's other work goes on while it runs.
- **At the merge.** A PR into a base the table matches doesn't run the device suites again around
  its own merge when a full device run passed on its own changes and only clean merges of the base
  came after it (#4492); the rules are in
  [verify-and-merge](workflow/verify-and-merge.md#device-suites-on-the-base-branch). merge-prepared
  asks without the proof-test rule (merge-prepared 1.6.0, #4594), and `[commands] device_paths` in
  `verify.toml` narrows the code the device stage covers, so a commit or a proof test in other
  code no longer keeps the suites at the merge.
- **A pass** makes its commit the last good one and forgets the merges it contains.
- **A failure** runs the suites once more on the same commit, to rule out a flaky test. A pass then
  holds nothing. A second failure **holds the queue's merges into that base**: an item reaching its
  merge waits, and WAITS ON says `merges into <base> wait: the device suites failed twice on
  <sha>`. Tickets of other bases, and the ticket runs of this one, go on. One
  `queue.branch_suites_failed` notification is sent, with the failing tests and the PRs merged since
  the last good commit; the base shows in `needs-you` for a person, `queue status` lists it under
  `Device suites on base branches:` and in the `branch_suites` key of its JSON (a held base is
  always current, so every form lists it), and `queue wait` returns `branch_suites_failed` (11).
  `queue branch-suites <repo> --base <branch>` shows any base on record, current or not.
- **A run that never got to its checks** (cancelled, its place in the pool lost, or ended before
  its step had a result) holds nothing and starts again after 10 minutes.
- **Lifting the hold.** After a fix lands, `conductor queue branch-suites <repo> --base <branch>
  --run` runs the suites again on the base's newest commit; a pass lifts the hold, and a failure
  keeps it. `--accept` lifts it without a pass, for example to let the fix's own PR merge: the
  newest commit becomes the last good one (`accepted`), the count starts over and the suites run
  again after the next merge (with `runs_only_at_release`, at the next run). `--accept` is a person's decision: an agent is refused in every watch
  mode. `--run` is a retry, which a watch mode may let an agent do. Without `--run` or `--accept`,
  the command shows the base: the setting, the merges counted, the run going on, the last run and
  its result, and the hold (`--json` for the same as JSON). `conductor_queue_branch_suites` does the
  same over MCP.
- A paused queue starts no run of the suites. A run going on when the queue is paused goes on.

Tests: `conductor-core/src/queue/runkon/host_tests/branch_suites.rs`.

### A build of the base branch

A repo that builds its own conductor takes its pipeline scripts from the branch a run works on, and
its `conductor` from the last release. A ticket whose scripts call a `conductor pipeline`
subcommand that its base branch has and the release lacks, or that answers differently there,
would fail at its review or its merge. So the queue keeps a build of conductor of each base branch
of such a repo, and the scripts ask it first (#4752).

- **Which repos.** The base branch's `.conductor/verify.toml` has the key `conductor` in the form
  `cargo run [flags] --bin <bin> [--]` (conductor-ai's `cargo run -q --bin conductor --`). The
  queue reads it from `origin/<base>`, never from a PR: a PR that changes the key changes neither
  what is built nor what runs. No other repo gets a build, and nothing changes for it.
- **When.** Before the next item on a branch starts, when there is no build that counts for the
  branch's head: the runner reads the head of `origin/<base>` when a lane first has items, after
  each merge into it, and every minute. A build counts for a later head when every file changed
  in between is under `.conductor/`, `docs/` or `.github/`, or is a `*.md` file. Any other file
  means a new build: a list of what the binary is built from could miss one, and cargo compiles
  only what changed.
- **Where.** `cargo build [flags] --bin <bin>` in the worktree `chore-build-conductor-<base>`, which
  keeps its `target/` between builds, on a thread of the runner holding a place in the
  [`compute` pool](#the-compute-pool) (`build conductor <repo> <base>`). The binary goes to
  `~/.conductor/branch-builds/<repo>/<commit>/conductor`, with the build's `build.log` and a
  `branch` file beside it. Only the newest build of each branch is kept, with any that a running
  item started with, and none once the branch is gone. A restarted runner finds a kept build again.
- **While it builds,** no new ticket run starts on that branch: those items show the held start
  `building conductor from release/0.53.3`. An item that already runs goes on with the build it
  started with, and its checks, merge and resumes are never held.
- **When it fails,** the next item on that branch that would start its run is parked as an item
  whose run failed: `parked`, `parked_from` `run`, with the usual `queue.item_parked` notice and
  the `parked_reason`

  ```
  branch build of release/0.53.3 at 1a2b3c4 failed: <the first error line> (log: <path of the log file>)
  ```

  The branch's other items show the held start `the build of release/0.53.3 failed; waiting for
  conductor-ai#123's retry`. `conductor queue retry <ticket>` of the parked item builds again.
  When that item leaves the queue, or the branch gets a new commit, the runner tries a build again
  by itself, and so does a restarted runner.
- **What the runs get.** The queue passes the build's path to the runs it starts and resumes, and
  their script steps, child workflows' too, get it as `CONDUCTOR_BRANCH_BUILD`.
  `lib-pipeline-conductor.sh` and `verify.sh` ask it first for `conductor pipeline …`, fall back to
  the installed conductor when it is unset or can't be started, and name in the step's log the
  binary that answered. `VERIFY_CONFIG_CONDUCTOR` still wins over both
  ([pipeline README](../pipeline/README.md#the-oldest-conductor-a-base-runs-on-min_conductor)).
- **What the build may run.** Only `conductor pipeline` subcommands, and no script calls `bump` or
  `smoke`, the two that open the database for writing. The others open no database or open it
  read-only, which never migrates it, so a base branch with a new migration can't lock out the
  installed binaries. The workflow engine, the queue and everything that records a run stay the
  installed conductor.
- **The order of the tickets.** The build is of the base branch, so a script can call a command
  only once it has merged: [docs/milestones.md](milestones.md#changing-a-milestone) has the rule,
  and verify's `pipeline command order` check fails a PR whose scripts call a subcommand new in it.

The build's state lives in the runner's memory; nothing new is stored. Tests:
`conductor-core/src/queue/runkon/host_tests/branch_builds.rs` and
`conductor-core/src/queue/branch_build/tests.rs`.

### Finishing without merging

Some PRs are approved by the pipeline but merged by a person later, after a QA pass or a release
train: `[[queue.finish_on_approve]]` rules in `.conductor/pipeline.toml`, read from the registered
checkout like `hold_merge` ([pipeline README](../pipeline/README.md#finishing-without-merging-queue-finish_on_approve),
#4076). A rule has `base` (a glob over the PR's base branch), `reason`, and optionally
`source_type` (`github`, `jira`, ...) and `workflow`. When an item's ticket run finishes approved
and a rule matches, the item never prepares or merges and the queue pushes nothing to its branch:

- **Without `workflow`** it becomes `handed_off` at once, with the rule's reason.
- **With `workflow`** that workflow first runs on the item's worktree in a `handoff` phase, which
  takes `agent` places and the usual usage admission like a ticket run. It gets `pr_number` when it
  declares that input. While it runs the item shows as `running`; when it completes the item is
  `handed_off`. When it fails the item is parked as a failed run, and `queue retry` resumes that
  run (from its failed step, or `--from-step`), or runs the workflow again; the ticket run is not
  run again.

A `handed_off` item is finished: `queue status` hides it without `--all`, its stage is `done`, and
STATE shows `Handed off: <reason>`. It needs no person from the queue and sends no notification.

- **Dependents** don't count it as done: they stay `pending`, WAITS ON names its PR's merge, and
  they start only once that PR merged into the base (or the ticket is otherwise done, as in
  [When a blocker counts as done](#when-a-blocker-counts-as-done)).
- Each poll asks GitHub about its PR, like a held item. Merged: the item becomes `merged` and its
  dependents go on. Closed without merging: it is parked as failed, which notifies and parks its
  dependents.
- `queue retry` and `queue approve` refuse it; `queue remove` takes it out.
- **Both kinds of rule matching** the same PR is a mistake in the file: the item is parked as a
  failed merge with a reason that names the `hold_merge` rule and the `finish_on_approve` rule.
- **An invalid rule** (an empty `base` or `reason`, an unknown key, or a `workflow` that isn't a
  workflow name or doesn't resolve in the worktree, the repo or its pipeline base) parks the item
  as a failed merge, as an invalid `hold_merge` does. Fix `pipeline.toml`, then `queue retry` it.
- A binary older than 0.46.0 refuses a `pipeline.toml` with the rule (the `[queue]` table allows no
  unknown keys), so upgrade every installed binary before adding one.

#### A merge the recipe refuses

A repo's verify recipe can refuse a PR on purpose (#4077): `verify-acceptance` returns
`refused.reason`, and `post-verification` stops the run with `refused: <reason>`
([verify-and-merge](workflow/verify-and-merge.md#how-a-recipe-refuses-a-pr)). When the item's
`prepare-merge` run ends refused, the item becomes `handed_off` with the recipe's reason, the same
end state as a rule without `workflow`: it isn't parked, needs no person, is not on needs-you and
sends no `queue.item_parked`, and its merge never starts. Everything above about `handed_off` items
applies: dependents wait for its PR's merge, and `queue retry` and `queue approve` refuse it. The
refused run itself can't be resumed. A rule is the cheaper way for PRs the queue knows in advance,
since it hands the item off without running `prepare-merge`. In a repo without `merge-prepared`,
whose queue merges with one `verify-and-merge` run in the merge phase, a refused run still parks
the item as a failed merge, because the end of that run ends the phase.

### Admission holds

A usage refusal holds only launches at least as big as the refused one, until the window resets.
A held kind isn't checked again before then. A hold keeps runs from starting; a run that was started
goes on, also from a gate or a wait for a slot. Ticket checks are held with the ticket runs.

| Event | Ticket runs (starts, `--from-step` resumes) and checks | Merges |
|---|---|---|
| A ticket start or resume is refused | held until the reset | still checked |
| A merge is refused | held until the later of their hold and the reset | held until the reset |
| A ticket start or resume is admitted | hold ends | hold ends |
| A merge is admitted | hold stays until its reset | hold ends |
| `conductor queue run` (live runner or a new one) | hold ends | hold ends |

The ticket-run hold is the runner's `admission_hold_until` and `admission_message` in
`queue status`, its JSON and `GET /api/queue`. The merge hold lives only in the runner's memory,
and ends when the runner restarts. Those fields don't have it: each approved item it holds shows
the refusal as the reason its start is held (`wait` `start_held`, see [Commands](#commands)).
Clearing a hold forces nothing; the
next launch goes through the check as usual.

After a switch of Claude account, or once a fresh `conductor usage --json` reading fits
(`conductor usage check <workflow> --repo <slug> --json` says `admitted`), `conductor queue run`
(or `conductor_queue_run`) is the way to clear a hold. Never edit the database.

- **Launch.** `verify-and-merge` starts in the item's worktree; its run is recorded as `merge_run_id`
  (the ticket run stays in `workflow_run_id`) before its process starts.
- **A merge that can't start** fails its item by the same rule as a start: at once when the
  failure is permanent (the repo has no `verify-and-merge`, say), after 3 attempts
  when it may pass. Otherwise it would hold its base forever.

| The `verify-and-merge` run | The item becomes |
|---|---|
| live (gated or not, also when it asks for a sign-off at its gate) | stays `merging` |
| completed (the PR is squash-merged) | `merged`; the same poll re-runs readiness, so its dependents become `ready` and start |
| failed on a usage limit with a resume pending | stays `merging` |
| failed with `a person must approve` in its refusal (the review was a COMMENT, and `verify-and-merge` can't ask at its gate) | waiting for a sign-off, with a notification |
| stopped because a person rejected its gate | failed with the note in the reason, with a notification. `queue retry` runs `verify-and-merge` again |
| failed otherwise (stale review, failing check, acceptance not met, ...) | failed with v&m's one-line refusal, with a notification |
| cancelled or deleted | failed with the reason, with a notification |

The refusal is the failed step's `result_text` (the `Script ... exited with code N` line
dropped), not the run's generic "Step failed" error. An approved item with no worktree
fails too.

### Disk space holds

A big milestone can fill the disk its builds run on, and then whatever runs fails, for no fault of
its own (#4449). So each poll, before it starts anything, the runner reads the free space on the
file system of `[general] workspace_root` (the worktrees and their build output) and on that of
its temp folder (`std::env::temp_dir()`, `$TMPDIR`), which may be another one. With less than
`[queue] min_free_disk_gb` (whole GB, 20 by default) free on either one:

- **Nothing new starts.** No ticket run starts or is resumed with `queue retry --from-step`, and no
  hand-off workflow ([Finishing without merging](#finishing-without-merging)) starts. Each such item
  shows `waits for disk space: <path> has <free> GB free, below [queue] min_free_disk_gb = <limit>`
  as the reason its start is held (`wait` `start_held`).
- **No new step gets a `compute` place** ([The compute pool](#the-compute-pool)): a step that asks
  for one waits in line, and the runner grants none. A run that holds a place keeps it, also for
  its next step. Every other pool gives places as before, so agent steps, ready checks,
  preparations and merges go on; a merge's own build and test steps wait at `compute`, and a merge
  that finishes frees its worktree ([Cleaning up after a merge](#cleaning-up-after-a-merge)).
- **What runs goes on**, and nothing is stopped or parked.
- **It ends by itself** at the first poll that finds enough free space on both: the held items
  start and the `compute` waiters get their places, with no command.

The hold is the runner's `disk_hold` in `queue status` (a `nothing new starts: waiting for disk
space since <time>: <path> has <free> GB free …` line under the runner), its `--json`,
`conductor_queue_status` and `GET /api/queue` (`runner_status.disk_hold`: `path`, `free_gb`,
`free_bytes`, `min_free_gb` and `since`), and `queue wait` returns `disk_hold` (10) once per hold
([Waiting for the queue](#waiting-for-the-queue)). When both file systems are short, `path` is the
worktrees'. One `queue.disk_hold` notification is sent when a hold begins, not one per poll, and a
runner restarted during the hold keeps its start time and says nothing again
([notification-hooks.md](notification-hooks.md)).

`0` turns it off: nothing is read or held. A reading that fails is logged (once while it fails the
same way) and holds nothing. Off unix there is no reading, so nothing is held there.

**A step that fails on a full disk says so.** When a failed step's output has `No space left on
device` or `os error 28`:

- the item's park reason starts with `the disk is full (No space left on device)` and ends with
  what to do: free disk space, then `conductor queue retry` resumes the run where it stopped;
- `conductor pipeline verify`, `pipeline acceptance-checks` and `pipeline quick-check` stop at that
  check and exit 75 with a line that says the disk is full, recording no result, so the stage step
  fails, no `fix-verify`, `lint-fix-impl` or `fix-failed-verification` agent starts, and a plain
  resume runs the stage again ([pipeline/README.md](../pipeline/README.md#the-verify-scripts-contract));
- `post-verification.sh` posts the report and stops the run without a fix when the failed
  criteria or checks show a full disk.

Conductor deletes no build output to make room: that is a person's call (`cargo clean` in an old
worktree, `conductor worktree cleanup`).

### A merge that waits at a gate

A merge run stops at a gate when a criterion needs a person, when the PR changes the review pipeline
(see [Sign-off](#sign-off)), when its review is blocked only by removed or flipped tests (see
[Removed or flipped tests](#removed-or-flipped-tests)), or when `iterate-pr` stops at a
pushback or its review limit after a base merge. That can take days, so the other work goes on
(#3855):

- **Other approved items merge, and `ready` items for the same base start.** The waiting item stays
  `merging`, and `queue status` shows its gate.
- **The answer is recorded at once, and the merge waits for its turn.** If another merge into the
  same repo and base is running, the reply to the answer says so (`waiting_for_merge` in the API). The
  run is suspended, and the runner resumes it when that merge ends. Answered merges go before new
  ones, in queue order. Without a live runner it waits until one runs.
- **Then it brings in the moved base** and merges:
  [When the base moved while the gate waited](workflow/verify-and-merge.md#when-the-base-moved-while-the-gate-waited).

A merge keeps its place at its gate when its `verify-and-merge` neither has a `sync-base` step
nor calls `merge-prepared` (template older than 1.9.0, also a run that started before the upgrade):
it would merge on a base it never saw. Since template 2.0.0 (#4216) the gate waits in a
`prepare-merge` child run and `sync-base` is a step of `merge-prepared`: the queue (conductor
0.38.0 or later) reads the call to `merge-prepared` in the definition the run started with, and
the gate of the `prepare-merge` run as the merge's sign-off or check. The queue still runs
`verify-and-merge`. A merge that ends with "prepare again" (a conflict or a failure after the base
moved) stops, and `conductor queue retry` runs it again from the start; a step that `--from-step`
names is one of verify-and-merge's own, `workflow:prepare-merge` or `workflow:merge-prepared`. So does one at a gate that conductor decides itself, such as `pr_approval`.

**Dependents start from the updated base.** `merged` is what the readiness rule waits for, and
the runner creates an item's worktree by fetching `origin` and cutting it from `origin/<base>`,
so a dependent that starts after a merge through `verify-and-merge` starts from a base that
contains it, even when the local base branch is stale or checked out in another worktree
(#3886). The local base branch is still fast-forwarded where git allows it. A fetch that fails,
or a base that isn't on `origin`, is a transient start failure: the item stays `ready`, is
retried, and fails after 3 attempts.

**A failed item blocks its dependents** (it isn't `merged`), and they wait behind it: see
[Failures and retry](#failures-and-retry).

**Criteria that need a person.** When `verify-acceptance` finds a criterion only a person can
check before the merge, the run asks at its `human_review` gate, with what to check in the
prompt ([docs](workflow/verify-and-merge.md#criteria-that-need-a-person), #3778). A sign-off is
asked in the same gate, and so is a removed or flipped test that nothing cites a decision for. The
`gate.waiting` notification is sent by the TUI and the API server, not by the queue runner, so
one of them must be running for it to arrive.

### When a blocker counts as done

A dependent becomes `ready` when each ticket that blocks it is done: its queue item is `merged` (or `closed` as already fixed; a `handed_off` one isn't done until its PR merged), a PR that closes it merged
into the base (GitHub), its own PR merged into the base (any tracker, #3880), or it is closed
(as completed, for GitHub). Its own PR is its queue item's `pr_number`, else the PR from its
item's worktree branch, else from the newest worktree conductor made for the ticket. So a Jira
blocker whose PR a person merged outside the queue counts as done without anyone closing it in
conductor. A blocker repo with no GitHub remote is never looked up this way. Each runner poll
asks GitHub afresh (at most once a minute), so such a merge shows up within a minute or so.

**Readers that don't ask GitHub (#4399).** The API (`GET /api/queue`: `detail.waiting_on` and
`wait`), and so the app, and the server's live events don't ask GitHub. They go by the answer the
runner stored: which of a ticket's blockers GitHub said were done when it was last asked, and they
leave those out.

- **When it is refreshed.** The runner stores it at every poll for each ticket waiting to start,
  also while its ready check is due or running and while the queue is paused, asking GitHub at most
  once a minute. A paused queue still starts nothing. `conductor queue status` and
  `conductor_queue_status` ask GitHub themselves, and store what they find too. With no runner
  running, the stored answer is the one of the last `queue status`.
- **A failed lookup** keeps the stored answer. **A blocker that is reopened** is listed again after
  the next lookup, within a minute or so while the runner runs.
- **Once only the ready check is left**, the item names no blocker: its wait is that of its check
  (a place in the `check` pool, or the pause while the queue is paused), and `check.state` says
  `due` or `checking`.

**A blocker that isn't a synced ticket (#4324).** GitHub's "blocked by" links and the `Depends on`
and `Blocked by` lines of a ticket's text can name an issue that conductor has no ticket for: its
repo isn't registered (`conductor repo register`), or it was never synced. The ticket sync stores
it with its state on GitHub, and the queue goes by that state:

| The blocker | The dependent |
|---|---|
| closed as completed | isn't held by it |
| open | waits: `o/r#1 is open; that repo isn't registered`, or `...; it was never synced` |
| closed for another reason (not planned, duplicate) | waits: `o/r#1 was closed as not planned; ...` |
| in a registered repo, with a PR that closes it merged into the base | isn't held by it |
| its state can't be read, or a link names an issue this account can't see | waits: `lookup_failed: ...` |
| a reference in the text that is no issue (or in a repo this account can't see) | starts, with a warning |
| a `part k` in the text that matches no synced ticket | starts, with a warning |

- **Where it shows.** `queue status` has the reason in WAITS ON and each warning on a line under the
  item. In the JSON the blocker is in `waiting_on` with `ticket_id` `null`, and the warnings are in
  `blocker_warnings`. `queue add` prints both for the tickets it adds, and its report has them in
  `held_by` and `blocker_warnings`.
- **It clears by itself.** The runner asks GitHub for the state at each poll, as for other blockers,
  and stores the answer for the readers that don't ask (see above), also while the ticket's check is
  due and while the queue is paused. Each ticket sync, of any repo, also tries every stored blocker
  again. Once the blocker's repo is
  registered and synced, it is an ordinary blocker, whichever repo was synced first.
- **Starting without it.** `conductor queue approve <ticket>` starts a `pending` ticket that waits
  only for such blockers, and names them. The answer is for exactly those: later syncs keep it, and
  a blocker added later holds the ticket again. When one of the ticket's blockers is a synced
  ticket, the approve is refused with its name and changes nothing. For a ticket held as not ready,
  one approve covers the check and these blockers, unless a synced one holds it too. A blocker you
  approved past that becomes a synced ticket holds again, as an ordinary one.
- **After an upgrade** to 0.44.0 the blockers are known once the ticket's repo has been synced.
  A ticket that started too early before may wait from then on.

### Removed or flipped tests

A review blocked only by removed or flipped tests that nothing cites a decision for doesn't fail the
merge: the run asks a person at the same `human_review` gate (#4301,
[details](workflow/verify-and-merge.md#removed-or-flipped-tests-at-the-gate)). It needs the
`ask_sign_off` input, as [Sign-off](#sign-off) does.

- The item waits at a gate with `needs_person` true, so `queue wait` returns `gate_waiting` and the
  clients offer Approve and Reject. The prompt lists each test's file, line and the reviewer's text,
  and says when a person accepted the same test at an earlier commit.
- **Approve** accepts them for the head in the prompt and merges of the base on top of it. Any other
  change sends the PR back to be prepared and reviewed. The review doesn't ask about an accepted test
  again while it stays removed or flipped (#4381, conductor 0.45.0 or later); a test that was
  restored and removed again, or another removed test, is asked about.
- **Reject** with a note, such as "restore the test", and the item fails with the note.
  `queue retry <ticket> --fix-from-note` then has an agent make that change
  ([Fixing from a gate's note](#fixing-from-a-gates-note)).
- Another blocking finding beside them still fails the item.

### Sign-off

A PR that changes the review pipeline gets its review as a COMMENT, not an approval (#3297), so a
person has to sign it off before it merges. The queue doesn't pre-check this: it always runs v&m,
so a PR a person approved on GitHub meanwhile merges without further ado.

**At the gate (#3846).** The queue passes `ask_sign_off=true` to a `verify-and-merge` that declares
that input (template 1.9.0, pipeline base 0.31.0). The run then verifies the PR and asks at its
`human_review` gate, together with any criterion that needs a person. The prompt links the PR and
names its head and the changed pipeline files. Answer it like any gate: in the iPhone app, the TUI,
with `conductor workflow gate-approve --ticket <repo>#<n> --step-id <step_id>` or
`conductor_approve_gate`.

- **Approve** and the PR merges, with no further step. The item stays `merging` meanwhile, and other
  work passes it ([A merge that waits at a gate](#a-merge-that-waits-at-a-gate)).
- **Reject** and the PR stays open; the item fails with your note as the reason.
- **No answer in 72 hours** fails the item, and `queue retry` asks again.
- **What the answer covers:** the head in the prompt, and merges of the base on top of it. Any other
  commit stops the merge, and so does a base conflict whose resolution changed a review-pipeline
  file. The item fails, and `queue retry` asks again
  ([details](workflow/verify-and-merge.md#sign-off)).
- **The notification is `gate.waiting`,** not `queue.item_parked`. The TUI and the API server send
  it, so one of them must be running; `queue status` and `queue wait` show the gate either way.
- Approving at `iterate-pr`'s review stop or pushback gate accepts findings. It isn't this sign-off.
  Neither is approving a gate that asked only about removed or flipped tests.

**With an older `verify-and-merge`** (no `ask_sign_off` input, or scripts older than the workflow),
v&m refuses and the item shows as
`sign-off` (stored as `parked` with `sign_off` = `needed`), the notification says so, and its
reason names the command:

```bash
conductor queue approve alpha#7    # or conductor_queue_approve
```

That records the sign-off (`sign_off` = `given`), moves the item back to `approved`, and the
runner reruns v&m with `sign_off=true`: `check-pr-ready` accepts the COMMENT review, with no
`human_review` gate for it (a person has just decided). A criterion that needs a person still
opens the gate. Every other check still applies. `approve`
refuses an item that waits for neither a sign-off nor one of the other two things it answers
([a not-ready ticket](#checking-tickets-before-they-start),
[a blocker that isn't a synced ticket](#when-a-blocker-counts-as-done)), and a repo whose `verify-and-merge` has no
`sign_off` input (a copy older than template 1.5.0): update it from the template.

**When the old way can go.** `queue approve`, `conductor_queue_approve`, the `sign_off` input and the
runner's check for `a person must approve` can be removed together, in the first minor release after
both of these are true:

- every repo that uses the queue pins pipeline base 0.31.0 or later, or has template 1.9.0 or later
  with the scripts of that version
- no queue item shows as `sign-off`

Removing them breaks a command, an MCP tool and a workflow input, so it needs its own issue.

## Failures and retry

An item that failed, needs a sign-off, is already fixed or waits behind another one is stored as
`parked`, with a reason (`parked_reason`) and the lane that parked it (`parked_from` in
`queue status --json`):

| Lane | When |
|---|---|
| `run` | the ticket run failed (`failed at <step>: <error>`, or `<check> failed[ (+N more)]: <its first error line>` when verify's checks failed), was cancelled, was deleted, found the ticket already fixed (see [Already fixed](#already-fixed)), or completed without an approved review (with the cause after it when a review stop was approved but can't count, for example because the review was incomplete), couldn't start (`couldn't start: <error>`), stopped at an agent step's turn limit twice in a row (`stopped at its turn limit twice in a row at step <step> (...)`, see [A step stopped at its turn limit](#a-step-stopped-at-its-turn-limit)), or its engine died too often (`interrupted: run <id> died after <n> resumes`) |
| `merge` | `verify-and-merge` refused (except a refusal by the verify recipe in `prepare-merge`, which hands the item off instead: [A merge the recipe refuses](#a-merge-the-recipe-refuses)), a sign-off is needed, the item has no worktree, or the merge couldn't start (`couldn't start the merge: <error>`; an error that may pass fails it after 3 attempts). The park ends by itself, as `merged`, when a person merges the PR into the base outside the queue (#3880). A hold for a person to merge (`held`, see [Merges held for a person](#merges-held-for-a-person)) is stored as a merge park too |
| `dependency` | an item it waits on failed, needs a sign-off, is already fixed or isn't ready (`waiting on <repo>#<n>`) |

An item its check found not ready is parked from the `run` lane with `check.state` `held` and
the reason `not ready: <its first question>`; it shows as *not-ready*. `queue recheck` checks it
again, and `queue approve` starts it anyway (see
[Checking tickets before they start](#checking-tickets-before-they-start)).

**Dependents.** Every queued item downstream of such an item (a `blocks` edge, transitively,
across repos, through tickets that aren't queued too) shows as `waiting` (the lane `dependency`),
with `parked_on` naming the root: the item that actually needs a person, even for a
dependent of a dependent. Only `pending` and `ready` items wait this way; one that
already started had its blockers merged. The set is recomputed from the database on every
poll, so it also follows a second root, a runner restart, and a root that is retried,
approved, closed as already fixed or removed: its dependents go back to `pending`. Independent
items keep starting.

**Notification.** A failure, a sign-off or an already-fixed item fires `queue.item_parked` ([notification
hooks](notification-hooks.md)) with the repo, ticket, PR number and URL, the reason, the
failing `run_id` and `failed_step`, `sign_off_needed`, and the `dependents` that now wait on it.
Dependents get none of their own, so one failure doesn't page five times. A merge the runner retries
itself after a transient GitHub error fires none until its last failure parks it for a person
([A transient GitHub error](#a-transient-github-error)). It is deduped on the
item, the run and the time it stopped, so a restarted runner doesn't announce it twice. An item that
shows as `sign-off` fires the same event with `sign_off_needed` true; a sign-off asked at the merge's
gate fires `gate.waiting` instead (see [Sign-off](#sign-off)). An already-fixed item fires it with
`already_fixed` true and the title "Already fixed, confirm".
`queue.empty` fires once when no item is left to run (every item merged, closed, failed, waiting,
already fixed or cancelled). Its text counts the failed, sign-off, already-fixed and waiting items
apart, and the items closed as already fixed; the fields `parked` and `parked_tickets` hold the
parked ones together, and `closed` counts the closed ones. An item being fixed counts as left to
run, so `queue.empty` doesn't fire while its mark counts (#3877).

**Retry.** `conductor queue retry <ticket>` (or `conductor_queue_retry`):

- A failed ticket run resumes from the step `queue status` recommends, the one it failed at, and
  keeps its finished steps (#4450). The message names the step: `Retrying alpha#12: its run
  resumes from step verify-build.` The item goes to `ready` with `resume_from_step` set, and the
  runner resumes it (`conductor workflow resume --from-step`) through the usage admission check
  and `max_concurrent`, like any start. One that can't be started fails the item again with the
  reason, after the same 3 attempts.
- A run paused at a step boundary (the [cost cap](#the-cost-cap), or any pause) goes on where it
  paused, with no step (#4561): `queue status` prints `conductor queue retry <ticket>`, the
  option's `from_step` is `null` and its text is `Goes on where it paused, after step <step>.`
  (`Goes on where it paused.` when no step has finished). A pause in a child run resumes that same
  child in place.
- `--from-step <step>` resumes the failed run from that step instead of the recommended one: that
  step runs again, a `workflow:<name>` step starts a fresh child, and a step that isn't in the run
  is refused.
- An item parked in its ticket run whose own run **completed after the park**, for example after
  `conductor workflow resume` outside the queue, while its PR is open, is taken on from that
  run's result (#4524): `--use-finished-run` (`action` `use_finished_run` in MCP, `POST
  /api/queue/{item_id}/use-finished-run` on the web), and `queue retry` without options. The item
  goes back to `running` on the completed run, and the runner reads the run's result at its next
  poll as if the run had ended while the item was running: an approved or accepted review goes on
  to preparing the merge, and any other review parks the item again (`the run completed without
  an approved review`), so it isn't merged. No new run starts. Nothing happens by itself: the item
  stays parked until someone retries it, because the reason it was parked may still matter. The
  runner notes such a run and checks that the PR is open at most once a minute, so the option
  shows up at its next look; a PR closed since is caught by `prepare-merge`. `--start-over` stays
  available. A run that failed, stopped or was cancelled, a closed or merged PR, and a park in the
  merge lane keep the options below. `--after` doesn't go with it.
- A run that can't be resumed (it completed, was cancelled or is gone, its worktree is gone, or it
  has no unfinished step) is refused with the reason and the command that starts it over,
  `conductor queue retry <ticket> --start-over`. Nothing changes.
- `--start-over` (`action` `start_over` in MCP, the `start_over` entry's `option` on the web)
  starts the ticket over: the item goes to `pending` (the readiness check makes it `ready` at its
  next poll) and a new run starts in the same worktree.
- An item that failed in `verify-and-merge` runs it again (`approved`). `--from-step` doesn't apply
  to it.
- An item whose merge run ended between the fix after a failed verification and its push runs
  its merge again as well, and that merge continues the fix (see [Continuing an interrupted
  fix](#continuing-an-interrupted-fix)).
- An item whose merge stopped at the `human_review` gate a person rejected with a note is fixed
  from the note with `--fix-from-note` (see [Fixing from a gate's note](#fixing-from-a-gates-note)).
  Without it, it runs the merge again as above.
- An already-fixed item is closed with `--close-as-fixed` (see [Already fixed](#already-fixed)).
  Without it, or with `--start-over`, it starts over.
- An item that only waits is refused (retry the item it waits on, which the message names), and
  so is one waiting for a sign-off (`queue approve`) and one that didn't fail. A refusal changes
  nothing, and of two retries at once only the first takes effect.
- A retry of an item marked as being fixed ends the mark. `--after <ticket>` makes any of these
  retries but `--close-as-fixed`, `--fix-from-note` and `--use-finished-run` wait for another item to merge first
  (next section).

The retried item's dependents go back to `pending` and become `ready` once it merges.

**What a retry can do.** Each failed item in `queue status --json`, `queue wait --json`, their MCP
tools and `GET /api/queue` has a `retry` object (`null` for any other item). Its `options` each
have an `action`, a `from_step`, a `description` for a person and the `option` that the API's retry
route takes for it (`null` for `close_as_fixed`, `fix_from_note` and `use_finished_run`, which have
a route each). The recommended one is first:

| The item | `options` |
|---|---|
| failed in the merge (`merge`) at the `human_review` gate a person rejected with a note | `fix_from_note`, then `merge_again` |
| failed in the merge (`merge`), otherwise | `merge_again`: run the merge checks again |
| failed in its run, whose own run completed after the park, with its PR open | `use_finished_run`: take it on from the run's result, then `start_over` |
| failed in its run, which can be resumed | `resume` from the step it stopped at, then `start_over` |
| parked in its run, which paused at a step boundary (the cost cap) | `resume` with no `from_step`: go on where it paused, then `start_over` |
| failed in its run, otherwise (the run completed, was cancelled or is gone, or its worktree is) | `start_over` |
| already fixed | `close_as_fixed`, then `start_over` |

`queue status` and `queue wait` print the command for the recommended option:
`--from-step <step>` for a resume, no option for a resume of a paused run, `--start-over` for a
start over, and no option for `use_finished_run`. `queue retry` without options does the same as the recommended option, except
for an already-fixed item, which it starts over. CLI, MCP and the web route have this default:
`POST /api/queue/{item_id}/retry` without an `option` refuses a run that can't be resumed with 409
`queue_retry_unavailable`; for a run that completed after the park it names `POST
/api/queue/{item_id}/use-finished-run`, which takes the item on. A resume at a `workflow:<name>` step starts that child workflow
afresh, so one at `workflow:iterate-pr` repeats the review rounds, but keeps the plan and the
implementation.

#### Fixing from a gate's note

When a person rejects the `human_review` gate of `prepare-merge` (or `verify-and-merge`) with a
note saying what to change, `merge_again` would only stop at the same gate on the same head. So
the item's `retry.options` list `fix_from_note` first (#4251). `conductor queue retry <ticket>
--fix-from-note`, `conductor_queue_retry` with `action` `fix_from_note` and `POST
/api/queue/{item_id}/fix-from-note` do it:

- The item goes back to `approved`, as for `merge_again`, and the runner starts `prepare-merge`
  again (`verify-and-merge` in a repo without the split) with two more inputs: `person_note`, the
  person's note, and `note_prompt`, the gate's prompt (the criterion and what was tried). The
  runner reads both from the rejected gate step of the item's last merge run, when it launches the
  run, so the note isn't stored anywhere else. The run after that one is a plain one again.
- Before its checks, `prepare-merge` makes one fix round for the note with
  `fix-failed-verification`: its agent gets the gate's prompt and the note as the instruction that
  wins, and the fix is built, tested, pushed and reviewed. The push posts a PR comment, `Fix for
  the note on <link to the gate's comment>: <short sha>`, with the note quoted. Then the run is a
  normal merge on the new head: every criterion is verified again, and the gate asks the person
  again if a criterion still needs them ([details](workflow/verify-and-merge.md#fixing-from-a-persons-note)).
- When the agent declines (the note asks for a design decision, or for something outside the
  PR), the run stops with its reason and pushes nothing. The item is failed again with that
  reason, and `merge_again` is offered as before.
- **No note means no action.** A rejection without a note, or with only whitespace, doesn't offer
  `fix_from_note`, and asking for it is refused with "the rejection has no note to fix from". So
  is asking for it on an item that didn't fail in its merge.
- `--after` doesn't go with it: retry it with `--fix-from-note` once the other item merged.
- A repo whose pipeline base is older than the `person_note` input (`prepare-merge` 1.3.0,
  `verify-and-merge` 2.1.0) can't take it: the launch fails the item again with
  `<workflow> has no person_note input`. Fix the PR by hand and retry with `merge_again`.

A bare `conductor queue retry` of such an item still runs the merge again: it never starts an
agent round nobody asked for.

#### Continuing an interrupted fix

`fix-failed-verification` commits its fix, builds and tests it with `verify`, and only then
pushes it. A merge run that ends in between (the machine slept, the process died, `verify` ran out
of time) leaves the worktree one or more commits ahead of the PR, and a plain merge again would
only refuse at `check-pr-ready`: the local branch is not the PR head. Since #4766 the retry that
`queue show` recommends, `conductor queue retry <ticket>`, carries on from that fix instead:

- **When.** `check-acceptance-fix` records each safe fix in its output: `fix_head`, the commit
  after the fix, and `fix_commits`. The queue looks for the newest `fix-failed-verification` run in
  the tree of the item's last merge run (its `prepare-merge` run, or `verify-and-merge` in a repo
  without the split) that recorded a fix and never completed `push-acceptance-fix`. The fix is
  continued only while the worktree is exactly that: `HEAD` is `fix_head`, the PR head the fix was
  made on is an ancestor of it, no merge is in progress and the tree is clean. The queue tells the
  fix agent's commits from any other by what the run recorded, never by a commit's author or
  message.
- **What the retry says.** Its action is still `merge_again`, with no new option or `--json` field.
  Its description says that it continues the fix and names the unpushed commits: "Continues the
  fix that run `<id>` committed and didn't push: builds and tests its unpushed commits `915bea2`
  fix: …, pushes them, reviews them, runs the merge checks again and merges the PR if they pass."
- **What it does.** The runner checks the worktree again when it launches `prepare-merge` (or
  `verify-and-merge`), and passes the recorded fix as the `continue_fix` input when the workflow
  declares it. `prepare-merge`'s first step, `continue-fix`, checks the checkout once more, and
  calls `fix-failed-verification` with the recorded inputs. That run skips its agent and
  `check-acceptance-fix`, and `verify` builds and tests the commits. A `verify` that fails fails
  the run, with the commits still local, as after any fix. Otherwise `push-acceptance-fix` pushes
  them (after the same safety checks) with its PR comment, the new commits are reviewed, and
  `check-pr-ready` goes on from the pushed head as in any preparation.
- **Anything else is refused as before:** other local commits (a person's, or those `verify`'s own
  fix agents made before the interruption, which no run recorded), a branch that diverged from the
  PR head, uncommitted changes, or a fix from before #4766, which recorded nothing. The merge
  check's refusal then names the commits the PR lacks, from the `local_ahead` fact, and a next
  step that can succeed: push them (`git push origin HEAD:<branch>`) or drop them (`git reset
  --hard <PR head>`) in the worktree, then retry. For such an item `queue show` recommends that step
  by hand first, with the worktree's path and branch, and lists the retry after it, whose
  description says it refuses until the branch is the PR head. Once the worktree's
  `origin/<branch>` is its `HEAD` again, the plain retry is the recommended one.
- A pipeline base older than the `continue_fix` input (`prepare-merge` 1.19.0, `verify-and-merge`
  2.2.0) gets no input, with a warning in the runner's log, and its merge again refuses the branch
  as above.

**From the app.** `POST /api/queue/{item_id}/retry` of the API server does the same retries. It takes
an entry's `option`, or without one does the recommended retry, and refuses one that no longer
applies ([body and codes](user-guides/getting-started-web.md#retrying-a-failed-item)). It only
records the retry: the runner, which has to be running on the Mac, starts it. The answer's `message`
says what happens, in the words of `conductor queue retry`. `POST
/api/queue/{item_id}/close-as-fixed` closes the issue and the item at once, and `POST
/api/queue/{item_id}/use-finished-run` takes an item on from its run that completed after the
park.

### A transient GitHub error

A brief GitHub outage shouldn't stop a milestone until someone notices (#4265). Two layers ride
one out.

**In the scripts.** The pipeline's `gh` calls go through `gh_retry` (`lib-gh-retry.sh`), which tries
a failed call again when its error looks transient. A GitHub server error (an HTTP 5xx, "No server
is currently available", bad gateway, service unavailable) is tried again after 2, 5, 10, 20, 30, 30
and 30 seconds, about 2 minutes in all (`GH_RETRY_5XX_DELAYS`). Any other transient error (a
timeout, an HTTP 429, a rate limit, a network error) keeps 2, 5 and 10 seconds (`GH_RETRY_DELAYS`).
When it gives up on a transient error, it writes one line to stderr after the error:

```
gh-retry: gave up on a transient error after <n> tries (<s>s): <first line of the error>
```

The script's own error, and so the parked reason, stays as it was. A script that keeps `gh`'s
stderr in a file passes this line on to its own stderr.

**In the runner.** When a run of the merge lane (`verify-and-merge`, `prepare-merge` or
`merge-prepared`) fails and its failed step's stderr log (the one `conductor_get_step_log` returns)
has that line, the runner retries the merge itself, as `queue retry --action merge_again` would:

- after **3 minutes** the first time, and **6 minutes** the second;
- at most **twice** since a person last retried or approved the item. The next such failure parks
  it for a person, and so does any failure without the line, at once, as before.

While it waits, the item is parked with its reason, but asks no person:

| `queue status` | |
|---|---|
| STATE | `retrying` |
| `wait` | `{"resource": {"kind": "transient_retry", "at": "<the next try, RFC 3339>"}}` |
| `needs_person` | false, with no `person_request`, and no `queue.item_parked` notification |
| `display` | `Retrying soon`, stage `approved`, tone `info`, icon `clock` |
| WAITS ON | `a transient GitHub error: the merge runs again at <HH:MM>` |

Its dependents wait behind it, and `queue wait` and `queue.empty` count it as left to run.
`queue retry` runs the merge at once instead, and starts the count over. The runner's own retry
waits for a [pause](#pause-and-resume) that holds merges, as any merge does.

When a failure after an automatic retry parks the item for a person, its reason is the original one
followed by ` (retried automatically 2 times after a transient GitHub error)` (`1 time` when the
second try failed for another reason).

The count and the time are kept in the runkon item's payload (`transient_retries`,
`transient_retry_at`), so they needed no migration.

### A CI check that failed on a download or network error

A required check can fail for the same kind of reason inside CI, with nothing wrong in the PR
(#4304). Before the merge steps (`check-pr-ready`, and every step that runs `wait-for-pr-checks`)
refuse on a failing required check, they look at the failed jobs of its GitHub Actions run. When every one of
them failed on an infrastructure error, the step runs `gh run rerun <run> --failed` and waits for
the checks again, so the item isn't parked.

- **What counts:** a line in the failed step's log with a failed or broken download, a DNS,
  connection or TLS error, an HTTP 429 or 5xx, or a lost runner. A job that failed only because
  a job it needs failed is judged by that other job.
- **What never counts:** a log with a test failure or a compile error, even next to such a line; a
  log with no known error; a check that isn't a GitHub Actions job.
- **Once per head commit.** A run that is above attempt 1, whoever reran it, isn't rerun.
- **It waits for the run to finish first,** because GitHub doesn't rerun a run in progress.
- **When the log can't be read or GitHub refuses the rerun,** the check refuses as before, with a
  `Note:` in the step's stderr saying why. A dry run reruns nothing.

The step's context names the job, the matched line and the rerun. When the rerun fails too, the item
is parked with `required check failing on <sha>: <names> (rerun once after an infrastructure error)`.
The patterns and the permission a rerun needs are in
[pipeline/README.md](../pipeline/README.md#rerunning-a-check-that-failed-on-infrastructure).

The other wait that needs no person while an item stays in its place is `base_conflict`, with the
files of a conflict a base check found: the item's own merge run resolves it at its turn
([Bringing the new base into the next PRs](#bringing-the-new-base-into-the-next-prs)).

### A step stopped at its turn limit

An agent step has a limit of turns: its `max_turns` in the `.wf` file, else `[agents] max_turns`
(100), unless `enforce_turn_limit = false` (#4089). An attempt that reaches it stops.

- **The first stop goes on by itself,** in a new attempt of the step, in a new session that starts
  from the worktree. It isn't a failure: the step shows the stopped attempt as `continued after N
  turns` (`workflow show`, the TUI, `workflow wait`), and nothing is notified. It is one of the
  step's `retries`, so it needs `retries` of 1 or more: with `retries = 0` the first stop fails the
  step, like any failure, and a different failure in between starts the count again.
- **A second stop in a row fails the run,** whatever `retries` are left. The item is parked from
  the `run` lane as a failure, is listed by `needs-you`, frees its place, and fires
  `queue.item_parked`. Its reason names the step, the turns, the limit and what changed in the
  worktree between the two stops, then the command that goes on:

  ```text
  stopped at its turn limit twice in a row at step implement (100 turns, limit 100); since the last
  stop: 3 files, +120 −14 (src/a.rs, src/b.rs, src/c.rs); go on with more turns: conductor queue
  retry alpha#12 --from-step implement --max-turns 200
  ```

  With no change it says `nothing changed since the last stop`. At each stop conductor records the
  worktree's state, untracked files included, as a git tree (`turn_limit_stops`); a git failure
  leaves what changed unknown. A step in a child workflow says so instead of the command, because
  `--max-turns` only reaches the run's own steps. When a [stuck sign](#stuck-signs) was seen on
  the step, the reason ends with it: `; seen: no change to the worktree in 20 turns (turns 31–50)`.
- **More turns:** `conductor queue retry <ticket> --from-step <step> --max-turns N` resumes the run
  from that step, in the same worktree, with a limit of `N` turns for that step of that run, for
  each of its attempts. The steps after it keep their own limit, and no config file changes. The
  limit is stored (`step_turn_limits`), so a restart of the runner or the engine keeps it. A retry
  or a resume without `--max-turns` gives the usual limit again. `--max-turns` needs `--from-step`,
  an agent step of the run, and is at least 1; it goes with no other retry option. The same is
  `max_turns` on `conductor_queue_retry`, and in the body of `POST /api/queue/{item}/retry` beside
  a `resume_from` option with a `step`. To stop instead, remove the item, or leave it.
- **Outside the queue,** the run fails with the same reason, and `conductor workflow resume <run>
  --from-step <step> --max-turns N` (`conductor_resume_run`, `max_turns` in the body of `POST
  /api/workflows/runs/{id}/resume`) goes on with more turns. A queue item's run takes it only
  from `queue retry`.
- **An agent** may give this answer once for an item, when the watch mode and the repo's policy
  allow `retry`, the worktree changed between the two stops, and the item is under its cost cap
  ([What is checked](#what-is-checked)). Otherwise it is refused (exit 74, `agent_not_allowed`). A
  person is never refused.

### Retry after another item, and being fixed

Often a person has already decided what to do about a failed item, in a Claude session say, and
the item only has to wait: for another ticket's fix to merge, or for a fix being made on its own
PR. Two commands record that, so the item stops needing a person (#3877). Neither adds a state:
the items stay `pending` and `parked`, and `needs_person` is false for both while they wait.

**`conductor queue retry <ticket> --after <other>`** (MCP: `conductor_queue_retry` with `after`)
records the retry, the one `queue retry` would make without `--after` (a resume from the
recommended step or `--from-step`, a start over with `--start-over`, or the merge again for an
item that failed in `verify-and-merge`) and makes the item `pending` until `<other>` merges. It keeps its runs until
then. WAITS ON says `waiting on <other> to merge, then <what>`, and the JSON has `waiting_after`.
The items behind it go back to `pending` and wait for its merge, like after any retry. The
runner, at each poll:

| `<other>` | The waiting item |
|---|---|
| merged, or closed as already fixed | is retried as asked. A ticket run first gets the new base: the runner fetches `origin/<base>` and merges it into the item's worktree (and pushes it when the item has a PR). A merge that conflicts, or a worktree with uncommitted changes, fails the item with `couldn't merge <base> into its worktree after <other> merged: <error>` |
| failed | is failed again: `<other>, which it waited on, failed: <its reason>` |
| needs a sign-off, or was found already fixed | is failed again: `<other>, which it waited on, needs a sign-off` (or `was found already fixed`) |
| removed from the queue | is failed again: `<other> left the queue before it merged; retry <ticket> again` |
| anything else, being fixed included | keeps waiting |

A failed-again item fires `queue.item_parked` and offers the retries it had before. A merge retry
gets no base merge from the runner: `verify-and-merge` fetches `origin/<base>`, merges it into the
PR when the branch lacks it, pushes and has the new head reviewed (`check-pr-ready.sh`), and the
runner starts it only once `<other>` merged, so the base has that change.

`--after` is refused, changing nothing, for a ticket that isn't queued, the
item itself, a ticket that can't merge before the item (a cycle: it waits on the item through
other `--after` waits or `blocks` edges, which the message lists), a ticket that needs a person
now (retry it, approve it or mark it as being fixed first) and together with `--close-as-fixed`.
A ticket that already merged is accepted: the retry is made at the runner's next poll, and the
runner merges the new base into the item's worktree first, as it does when the other ticket merges
later. A waiting item can't be retried
again; remove it from the queue to drop the retry.

**`conductor queue fixing <ticket> --note <text> [--for <hours>]`** (MCP: `conductor_queue_fixing`)
marks a failed item as being fixed, for 4 hours unless `--for` says otherwise (1 to 24). The note
is required, at most 200 characters. The item shows as `waiting`, WAITS ON says `being fixed:
<note> (until HH:MM)`, and the JSON has `being_fixed` (`note`, `since`, `until`). It stays
`parked` with its reason and retry options. The runner never starts it, and the items behind it
keep waiting on it; a refused retry of one of them says it is being fixed. Running the command
again replaces the note and restarts the clock. Only a failed item can be marked: a sign-off,
an already-fixed item and one that waits each say what to do instead.

The mark ends when:

- the item is retried (with or without `--after`);
- `conductor queue fixing <ticket> --clear` removes it, with no notification;
- its time runs out. The item needs a person again from that moment. At its next poll the
  runner clears the mark and fires `queue.item_parked` once more, with the reason `marked as
  being fixed ("<note>") <N>h ago, and the mark ran out: <the failure>`, so a forgotten fix
  doesn't disappear.

While the mark counts, the item counts as left to run: `queue wait` doesn't return
`nothing_to_run` and `queue.empty` doesn't fire.

### Holding a merge until another ticket merges

Two PRs on the same base can be fine apart and break together: once the first merges, the second
no longer builds. **`conductor queue hold <ticket> --after <other>`** (MCP: `conductor_queue_hold`)
holds `<ticket>`'s merge until `<other>` merges or is closed as fixed (#3933). It is for an item
that is `pending`, `ready`, `running`, `gated` or `approved`; a parked, failed, merging or finished
item is refused.

- The item keeps its state, its PR and its run: a ticket run already going keeps going, and only
  its `verify-and-merge` waits. The approved items behind it in the queue may merge first.
- `queue status` shows it with WAITS ON `merge held until <other> merges`, and the JSON has
  `waiting_after` with `hold: true` and `action: merge_again`. It needs no person while it holds,
  and `queue wait` doesn't return for it.
- When `<other>` is done, the hold no longer keeps the merge back and the item merges at its turn.
  The runner clears it when the item is next in line for a phase, so it may still show while a
  ticket run goes on. `verify-and-merge` brings the new base in itself.
- When `<other>` fails, needs a person (a sign-off, already fixed or not ready) or leaves the
  queue, the hold ends with a reason such as `<other>, which its merge waited on, failed: <its
  reason>`. An `approved` item is then parked as a failed merge at once, with a
  `queue.item_parked` notification, and `queue retry` runs its merge again (`merge_again`, which
  may ask for a sign-off again, as any merge can). An item that hasn't reached `approved` goes on
  with its run and parks the same way once it does.
- `conductor queue hold <ticket> --clear` ends the hold, and an ended one that hasn't parked the
  item yet. Holding an item again replaces its hold.
- `queue remove` and `queue clear` take out an `approved` item that only holds; they still refuse
  one whose merge is in flight.

It is refused, like `retry --after`, for a ticket that isn't queued, the item itself, a ticket that
can't merge before the item (a cycle through `blocks` edges, `retry --after` waits and other
holds) and a ticket that needs a person now. A ticket that already merged is accepted, and the
hold doesn't keep the merge back.

How it differs from `queue retry --after`: that one is for a *failed* item, which becomes
`pending` and has a retry applied once the other ticket merges. A hold changes no state and applies
nothing; it only keeps the merge from starting. runkon holds an item after one other item at a time,
so an item that waits to be retried after another can't be held until that retry is made. A hold
stored by 0.43 or 0.44 keeps holding after the upgrade: it is read as a hold, and the runner makes
it runkon's merge-phase hold at its next poll.

### Already fixed

When `ticket-to-pr`'s plan finds every acceptance item already met on the base, it sets
`already_fixed`, `report-already-fixed` comments the evidence on the issue, and the run completes
with no PR (#3682). The runner doesn't count that as a failure (#3891). It parks the item as
*already-fixed*, which needs a person (`needs_person` true) and holds back the items that wait on
it, with the reason

```
already fixed on <base> by <commit>: confirm and close the issue (evidence: <comment url>)
```

The `by <commit>` part is left out when the plan named no commit. When the comment's URL isn't
known (a ticket outside GitHub, or a pipeline base before 0.32.0, whose `report-already-fixed`
doesn't emit `comment_url`), the evidence is the ticket's URL and the run. The JSON has an
`already_fixed` object with the `run_id`, the `base`, `fixed_by` and `comment_url`. The runner
recognizes the outcome by the `report-already-fixed` step completing with the `already_fixed`
marker, or by a plan that set `already_fixed` with no step after it.

A person decides:

- **`conductor queue retry <ticket> --close-as-fixed`** (`action` `close_as_fixed` in MCP, `POST
  /api/queue/{item_id}/close-as-fixed`, the recommended option) closes the GitHub issue as completed,
  with a comment that links the evidence, then makes the item `closed`. If the issue can't be
  closed, nothing changes. A ticket outside GitHub isn't closed: the message says to close it in
  its tracker. A `closed` item is finished and keeps its `already_fixed` object. It counts as done
  for the items that wait on it, as `merged` does, so they go back to `pending` and become `ready`.
- **`--start-over`** (or `queue retry` without options) starts the ticket over, for a person who
  disagrees with the plan.

## Checking tickets before they start

When tickets are added to the queue, the runner checks that each new one is ready before it starts
any work on them (#3872). It runs `qualify-ticket-comment` on the ticket: the same assessment as
`ticket-to-pr`'s `qualify=true`, which posts (or updates) one marked comment on the issue with the
verdict.

- **When.** Every item a `queue add` creates gets a check that is *due*, and its own work starts only
  after it. Checks run beside ticket runs and merges, so the queue goes on with the tickets that are
  ready while later ones are checked. A ticket is checked before its blockers are done, so its
  questions come early. Items added before this existed aren't checked.
- **As many at once as the `check` pool has places,** one by default (`conductor queue pool set
  check <n>` changes it live), in queue order. A due ticket waits while earlier ones take the free
  places, and shows `waiting for a place in check`. Only the tickets about to start their check
  are read from GitHub. A check has a pool of its own and takes none of the `max_concurrent`
  slots, so a check's agent can work beside them.
- **Usage.** A check goes through the usage admission check like any ticket run, and a refusal
  holds it, and ticket runs, until the window resets (see [Admission holds](#admission-holds)). A
  check run that hits the usage limit isn't a failure: its waiter resumes it, or, when no resume
  is coming, the check runs again after the reset. After the third such end the ticket starts
  unchecked.
- **A current base.** The check runs from the repo's registered checkout, so it loads the
  pipeline base that checkout pins. Before a check, the runner fetches `origin` and fast-forwards
  the checkout's default branch to `origin/<default>`, as `worktree create` does, at most once a
  minute per repo (#3979). A checkout with uncommitted changes is left alone, as is one that has
  diverged; the runner logs why, and logs a warning naming both pins when the checkout's still
  differs from `origin`'s. The runner also fetches the item's base branch, at most once a minute
  per repo and branch, so a change to the [repo's own rules](#rules-of-your-own) there is seen
  (#4011). When that fetch fails it logs a warning and uses the branch as last fetched.
- **The verdict** is *ready*, or *not ready* with the assessment's questions (`has_open_questions`
  or `should_close`, as `apply-qualification-label.sh` reads them). It is stored per ticket with
  a fingerprint of the ticket's title, body, label names and comments, and of the repo's
  `.conductor/ready-check.md` at the item's base branch (#4011). The check's own comment (the
  one with `<!-- conductor:assessment -->`) and the labels it sets (`qualified`, `needs-work` and
  `pending-close`) are left out, so posting the verdict doesn't count as a change. A label never
  stands in for a verdict: it doesn't say which version of the ticket was checked. A ticket
  whose fingerprint still matches its verdict isn't checked again: not after a runner restart,
  and not when it is removed from the queue and added again.
- **Rules of your own.** A repo adds rules to the check in `.conductor/ready-check.md`: see
  [Rules of your own](#rules-of-your-own).
- **Blockers.** The check is told the queue's view of the ticket's blockers, in the
  `queue_blockers` input (#3921): each blocker that hasn't merged (what `queue status` shows as
  `waiting_on`), its state, whether it is queued and whether the queue waits for it. A blocker
  the queue waits for, one that is queued and open, doesn't hold the ticket: the assessment
  names it and judges the rest of the ticket as if it had merged. These still hold it: a
  dependency written only in the ticket's text, a blocker that isn't queued, one closed as not
  planned, and questions that can't be answered until the blocker's code exists (each names the
  blocker). The input also lists the blockers that aren't synced tickets, with their state (#4324),
  the ones a person started the ticket without, which don't hold it, and the references that are
  probably a typo. Other open questions hold the ticket for themselves, not for its blocker. A repo
  whose `qualify-ticket-comment` predates the input isn't given it and gets the old rule: any
  open blocker holds the ticket, and the runner logs that once per repo, naming the base. A held ticket isn't checked again by itself when its blocker
  merges; edit or comment on it, check it again, or approve it.
- **Not ready.** The item is held: parked as *not-ready*, with the reason
  `not ready: <its first question>` and every question in `check.questions`. It needs a person
  (`needs_person` true, `queue wait` returns `parked` with the cause `not_ready`). The items
  that depend on it wait behind it; the others go on. `queue status` shows a few lines of the
  questions under the item, and its `waiting_on` lists the blockers it will wait for once it is
  started, as for a pending item (#3979).
- **All together.** Once no check is due or in flight, one `queue.items_not_ready` notification
  lists every held ticket with its first question ([notification hooks](notification-hooks.md)).
  Held tickets get no `queue.item_parked`. The same set isn't announced twice; a ticket held
  again after it changed is.
- **Answering.** Edit the ticket, comment on it, or add or remove a label. The runner re-reads each held ticket with
  `gh` when a ticket sync saw it, and otherwise every 5 minutes (the sync doesn't fetch
  comments). A change to the repo's `.conductor/ready-check.md` on the base branch counts too.
  Once its fingerprint changed, the runner waits until it has stayed unchanged for
  `[queue] recheck_after_seconds` (default 90) before it checks the ticket again, and reads it
  once more when that time is up (#4005). Each change it sees in that time starts the wait over, so
  answering in a few edits (the body, then a comment, then a correction) gets one check. Meanwhile
  the item stays held, with a note that it is waiting for its edits to settle. Then the item goes
  back to `pending`, its check is due again, and it starts once it passes. Its dependents are
  released meanwhile. A ticket that changed while its check ran is checked once more after it,
  however many edits it had. That is also so when the check found it ready: it is held, with a
  reason that says it changed during its check and isn't in a `queue.items_not_ready`
  notification, and doesn't start before the second check passes.
- **Settling.** Such a ticket, found ready but edited while its check ran, shows as `settling` in
  `queue status`, with the time its re-check is due (`changed during its check: checked again at
  <time>`). In `--json` its `check.state` stays `held`, and `check.settling_until` is that time
  (RFC 3339); it is null on every other item. Each further edit starts the time over and moves it.
  The runner checks the ticket again by itself, so it needs no person: `needs_person` is false,
  and it isn't in `GET /api/needs-you`, the MCP tools' needs-you list or the app. It holds its
  dependents as a not-ready item does, and counts as left to run, so `queue wait` doesn't return
  for it (#4220). If the re-check holds the ticket as not ready, it is an ordinary not-ready item
  from then on. `queue approve`, `queue recheck` and `queue retry` work on it as on a not-ready
  item.
- **Answer and check again:** `conductor queue answer <ticket> --body-file <file>` (or `--body
  <text>`; `--body-file -` reads stdin), MCP `conductor_queue_answer` (`ticket`, `body`), #4519.
  One call does what otherwise takes four: it posts the text as a comment on the ticket's GitHub
  issue with the `gh` account in use, syncs the issue (its "blocked by" links and the state of each
  blocker, and each blocker that is a synced ticket, read again; the comments aren't stored, the
  check reads them from GitHub), then checks the ticket again as `queue recheck` does, without
  waiting for `recheck_after_seconds`. So a "blocked by" link added just before the call is known
  to that check, with no full sync of the repo.
  - **Refused, posting nothing:** a ticket that isn't held as not ready or settling
    (`queue_item_not_held`), one that isn't a GitHub issue (`queue_answer_not_github`: answer it
    in its tracker, then run `queue recheck`), an empty text (`queue_answer_empty`), a text that
    names a private registered repo (as [`github check-text`](private-names.md) finds it, exit 29),
    whatever `queue recheck` refuses, and an agent without `answer_holds`. Its own refusals exit
    75.
  - **After the post,** if the sync or the check fails, the comment stays. The error (exit 76)
    says it was posted, with its URL, and which command to run next: `conductor tickets sync
    <repo>` then `conductor queue recheck <ticket>` after a failed sync, `conductor queue recheck
    <ticket>` after a failed check. Don't post it again.
  - It is recorded as a `recheck` with the detail `answered: <status>`
    ([What happened since](#what-happened-since)).
- **Start it anyway:** `conductor queue approve <ticket>` (`conductor_queue_approve`). The item
  goes back to `pending`, its check shows as `overridden`, and it isn't checked again. When it
  waits only for [blockers that aren't synced tickets](#when-a-blocker-counts-as-done), it starts
  without them, and the command names them.
- **Check it again:** `conductor queue recheck <ticket>` (`conductor_queue_recheck`,
  `POST /api/queue/{item_id}/recheck`, #4303). It works on any ticket that hasn't started and was
  checked: one that passed, one held as not ready (settling too), one whose check failed to run and
  one started anyway that still waits. It forgets the verdict and checks the ticket at once, without
  waiting for `recheck_after_seconds`. The ticket doesn't start before that check ends, and is held
  if it isn't ready. It keeps its place in the queue and its blockers.
  - **After editing a ticket that passed,** run it: the runner re-reads only held tickets, so an
    edit to one that passed starts no check by itself, and `queue status` doesn't mention it.
  - **Refused,** with the reason: a ticket that started, failed or finished, one that has a worktree
    or a PR from an earlier start, one added with `--no-check`, one whose check was skipped, and any
    ticket of a repo with `queue_check = false`.
  - **Already due or running:** nothing changes, and the command says so.
  - **`conductor queue retry <ticket>`** still checks a held ticket again (`action` `check_again` in
    MCP, `POST /api/queue/{item_id}/retry` with `{}`), but not one that passed. `--from-step`,
    `--start-over`, `--close-as-fixed` and `--after` are refused for a held ticket.
- **A check that fails** (an error, not a verdict: the run failed, was cancelled, couldn't start
  or gave no verdict; the ticket couldn't be read; a ticket outside GitHub) doesn't hold the
  ticket. Its check shows as `failed` with a note that says why, and it starts unchecked. That isn't a
  verdict, so a ticket that is queued again later is checked again. A repo
  on a pipeline base without `qualify-ticket-comment` gets that note on every ticket.
- **Skipped.** A ticket that already has an active worktree or a PR isn't checked: its check
  shows as `skipped`.
- **Turning it off.** `conductor queue add --no-check` (MCP `check: false`) adds tickets without
  the check, and `[repos.<slug>] queue_check = false` in `~/.conductor/config.toml` turns it off
  for a repo. Without a check the queue behaves as before.
- **What it costs.** Measured on 545 agent steps of past `qualify-ticket-comment` runs: about
  $0.18 and 66 seconds a step, and a check has two (fetching the ticket's context and assessing
  it). So a check costs about **$0.36 and 2 minutes**, roughly 1 point of the 5-hour window, and
  a ten-ticket milestone about 10 points.

`queue status --json`, `conductor_queue_status` and `GET /api/queue` show each item's `check`
(`null` when it isn't checked): `state` (`due`, `checking`, `passed`, `held`, `failed`,
`skipped` or `overridden`), `note`, `run_id`, `fingerprint`, and the ticket's stored `verdict`,
`questions` and `checked_at`. `queue status` shows a due or running check in WAITS ON, and a
failed one's note. `queue add` says how many tickets will be checked.

### Tickets nobody has read, and untrusted authors

Before a GitHub ticket starts, the runner reads its labels and its author from GitHub, and holds
it in two cases (#4600). A held ticket starts no check, no worktree and no run, and no agent
works from its text.

- **The label `needs-triage`.** Nobody has read the ticket yet. Conductor never adds the label:
  a person, or a GitHub rule of the repo, puts it on. The hold ends when the label is off: take
  it off with `gh issue edit <n> --remove-label needs-triage`, and the ticket starts within five
  minutes, at the runner's next read. `queue approve` doesn't end this hold: it is refused with
  that command.
- **An author who isn't trusted.** The author's association with the repo must be `OWNER`,
  `MEMBER` or `COLLABORATOR`, or `[queue] trusted_authors` in `~/.conductor/config.toml` must
  list their login (compared without regard to case), for example a bot of your own. Any other
  author (`CONTRIBUTOR`, `NONE`, ...) holds the ticket, and so does an author who can't be read
  (a deleted account). The hold ends with a person's `conductor queue approve <ticket>`, once
  they have read the ticket. The approval is for the title and body that were read when it was
  given: if either changes before the ticket starts, it is held again, and needs another
  approval. Its first run is not held again later.

With both, the label is shown first, and has to come off before the approval.

- **Only a person.** An agent's `queue approve` (or `queue retry`) of a held ticket is refused in
  every watch mode, `night` too, with the hold's reason; nothing changes.
- **With the ready check off too.** Both holds apply to tickets added with `--no-check` and to
  repos with `queue_check = false`. With the check on, a held ticket is checked only after its
  hold ends.
- **Reading.** The runner reads a waiting ticket at most once a minute, and every five minutes
  while it is held, and at once after a ticket sync changes it. Until the first read succeeds
  the ticket is held, with the error as its reason; a failed read later keeps the holds of the
  last one. Tickets outside GitHub, and items that already have a worktree, a PR or a run, aren't
  read.
- **Shown.** The item is `parked` with `not ready` as its state, `needs_person` set, and the
  reason in `parked_reason` (for example `not ready: has the label needs-triage`). `queue status
  --json`, `queue show --json`, `conductor_queue_status` and `GET /api/queue` also give each
  hold in `start_holds`: `{"kind": "needs_triage"}`, or `{"kind": "untrusted_author", "author":
  "<login or null>", "author_association": "<association or null>", "changed_since_approval":
  <bool>}`. `queue add` accepts such a ticket and prints `<ticket> will be held: <why>`.

What isn't covered:

- **Comments.** Only the title and body are judged; an untrusted author's comment on a trusted
  ticket can still reach an agent that reads the comments.
- **Tickets outside GitHub** (Jira) aren't read, so they aren't held.
- **Runs started outside the queue** (`conductor workflow run`, MCP) aren't held.
- **An agent with the owner's GitHub login** can take the label off itself; the hold stops only
  an agent that goes through the queue's own commands.

### Rules of your own

A repo can add rules to the ready check in `.conductor/ready-check.md`, in plain words (#4011).
Without the file, the check applies only the shared criteria
([Qualifying a ticket](../pipeline/README.md#qualifying-a-ticket)). The file can link the
pipeline base's [ticket guide](../.conductor/prompts/writing-tickets.md), which covers the shared
criteria, and add only the repo's own rules.

For example, a repo whose screens need a design sign-off before work starts:

```markdown
# Ready check rules

- **Design sign-off.** A ticket that changes how a screen looks needs the label `design-ok`,
  added by `octocat`. Check who added it in the issue's events
  (`gh api --paginate repos/<owner>/<repo>/issues/<n>/events`). A label added by anyone else
  doesn't count.
```

- **Where it is read from.** `origin/<the item's base branch>`, so a rule takes effect once it is
  merged into the branch the queue's PRs target. A copy in the checkout's working tree isn't used.
- **The rules only add.** The check applies every shared criterion first, then the file's rules. A
  rule that skips or relaxes a shared criterion ("pictures aren't needed") is ignored, and the
  assessment says so. The ticket's own text can't change or turn off a rule.
- **What the assessment says.** It names each rule it applied, and quotes the rule when it holds
  the ticket.
- **When tickets are checked again.** A change to the file on the base branch changes the
  fingerprint of every ticket queued for that branch: held tickets are checked again, and a due
  ticket's stored verdict isn't reused. A ticket that already passed isn't checked again. Any
  label change on a held ticket, even an unrelated label, also costs one more check.
- **An older pipeline base.** A repo whose `qualify-ticket-comment` predates the
  `queue_base_branch` input, or that overrides `assess-ticket-readiness.md` without the
  **Repository rules** section, doesn't apply the file.

## Usage limits

A run that failed on a Claude usage limit isn't a failure: the #3492 waiter resumes it after the
reset, and the item stays `running` (or `merging`). A merge keeps its place meanwhile, so no other
merge into its base starts. Two short windows used to
look like failures and are closed in `classify_run`: the seconds between the engine marking the
run failed and recording the reset time (a failure with a usage-limit message and a known reset
that ended less than 30 seconds ago still counts as pending), and the moment the waiter hands
the run to the resume (the waiter's pid stays on the run until the resume marks it `running`
again).

Without a waiter nothing resumes the run by itself, and its item stays `running` (or `merging`): with
`[usage] auto_resume` off (the default), after `auto_resume_max` resumes, or once the waiter gave up.
[Resuming a queue item's run](#resuming-a-queue-items-run) says how to go on then, or before the
reset.

## Upgrading from 0.34

0.34 can't be upgraded to 0.36.0 or later directly: go through 0.35.x. 0.35 moves the queue to new
tables (#4021), and 0.36.0 drops the old ones (#4033). The first 0.35.x binary that opens
`conductor.db` migrates it and copies the queue once. Before that:

1. **Let the queue drain.** `conductor queue pause --let-merges-finish`, and wait until `in_flight` in
   `conductor queue status --json` is false. Then see that no workflow run is live at all
   (`conductor workflow active`): a `gated` item doesn't count as in flight, but its run has an engine
   too. A 0.34 engine that is still alive at the switch keeps asking the old tables for a slot, and may
   wait forever after its gate is answered. Answer the gate first, or stop the run's process: the new
   runner then resumes the run at its gate.
2. **Stop the runner** with the old `conductor queue stop`.
3. **Back up the database,** with nothing running:
   `sqlite3 ~/.conductor/conductor.db ".backup '$HOME/.conductor/conductor-0.34.db'"`. A plain copy of
   the file misses what is still in `conductor.db-wal`.
4. **Upgrade all binaries together,** as for any migration
   ([schema compatibility](architecture.md#schema-compatibility)), restart the API server and the TUI,
   and reconnect the MCP server.
5. **Start the runner:** `conductor queue run`, then `conductor queue resume`.

Then upgrade to 0.36.0 or later, again with all binaries together. `conductor queue status` run once
with 0.35.x is enough to record the move.

**The refusal of 0.36.0 and later.** When the move isn't recorded in `conductor.db`, every command
that opens it says `this database's queue was never moved to runkon-queue's tables …` and changes
nothing, also when the old queue is empty. Install conductor 0.35.x, follow the steps above, then
upgrade again.

**The refusal of 0.35.x.** While a 0.34 runner is alive, every 0.35.x command that opens the
database says `the queue runner of an earlier conductor still runs (PID …)` and changes nothing. Stop that runner
with the conductor it was started with (`conductor queue stop`) or, when that binary is already
replaced, with `kill <pid>`. Runs that were started go on.

**What is copied.** Every item with its order, state, runs, PR, holds, marks and retries, the stored
verdicts of the ticket checks, and a pause in force. `cancelled` items are not: the queue has no such
state any more. An item that said a run was going but had none recorded starts that phase again. A
usage hold isn't copied; the next start asks again.

**Going back to 0.34** needs the backup: a 0.34 binary refuses the migrated database. Stop the runner
(`conductor queue stop`) and everything else that uses the database, move `conductor.db`,
`conductor.db-wal` and `conductor.db-shm` away, put the backup in place as `conductor.db`, and install
the old binaries. What happened since the backup isn't in it, so check by hand: PRs that merged or
were opened, worktrees that were made, and tickets that were queued.

**Going back from 0.36 to 0.35** needs a backup taken before that upgrade, in the same way: a 0.35
binary refuses the migrated database, and the dropped tables don't come back.

## Running a build from a branch with a new migration

The runner opens `~/.conductor/conductor.db` like every binary does. Never run a branch's
build against the real home when the branch adds a migration (the older installed binaries are
then locked out); use a scratch `CONDUCTOR_HOME`, with `CONDUCTOR_DB_PATH` unset
([why](architecture.md#schema-compatibility)).
