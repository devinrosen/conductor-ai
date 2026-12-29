# Writing tickets the pipeline can prove

This guide is for a person or a session filing a ticket that the pipeline will implement: plan,
code, review, verify each acceptance criterion and merge, with no person in the loop until the
gate before the merge. Over two nights of queue runs across three repos, most stops came from
how tickets were written, not from the work: 18 of 56 ready checks held a ticket, and three
merges stopped on a criterion nobody could prove.

It ships with the pipeline base, so every repo has it. Read it on GitHub
(`https://github.com/devinrosen/conductor-ai/blob/main/.conductor/prompts/writing-tickets.md`)
or in the fetched base (`~/.conductor/pipeline-base/<version>/prompts/writing-tickets.md`).

The ready check (`assess-ticket-readiness`) cites these sections by name when it holds a ticket
for a reason this guide covers. Fix the ticket as the section says, then have it checked again.

## Numbers and limits

Settle every number, limit, timeout, threshold and name the work needs: "retry 3 times, 10
seconds apart", "the flag is `--dry-run`". If you don't mind which, say so outright: "the plan
may choose the timeout". A ticket that leaves a choice open, or offers two designs without
picking one, is held until a person decides.

- Before: "Add a retry with a sensible limit."
- After: "Retry up to 3 times, 10 seconds apart" or "Add a retry; the plan may choose the limit."

## Provable criteria

Each acceptance criterion must be something the pipeline can do and then show to be true.

What the pipeline does: an agent edits code in a worktree, runs the repo's build and tests and
the commands in the repo's `.conductor/verify-recipe.md`, commits, pushes, opens a PR and writes
its description, and comments on the PR and the issue. Before the merge, an agent checks the
PR's branch against each criterion by following that recipe.

What it doesn't do, unless the repo's verify recipe says it can: use a physical device or a
simulator, sign in to another service, attach screenshots, deploy, act in another system, work
on a copy of a real database, or use a package that isn't published yet. A repo's verify recipe
can widen what counts as provable; read it before writing the criteria.

- Before: "The migration runs cleanly on the production database."
- After: "A test runs the migration on a database built from the fixture schema and checks the
  new column," plus, if it matters, a by-hand check (next section) for the real copy.

A criterion the pipeline can't prove, and that isn't marked as a by-hand check, holds the ticket.

## By-hand checks

A criterion that needs a person, a device or the real database is a by-hand check. Mark it as
one, for example "checked by a person on a device before the merge". The verifier leaves it to
the person gate before the merge, which asks about it.

Also say what counts as done when nobody can run it, for example "if no device is available,
the unit tests of the layout are enough" or "if the multi-server setup isn't there, the
integration test with two in-process servers is enough". Without that line the gate has nothing
to fall back on and waits for the setup. The ready check doesn't hold a ticket for a missing
line, but it notes it.

## Investigations

A "find out why" ticket says what counts as done when the failure doesn't reproduce, for
example "if it doesn't reproduce in 20 runs, add logging around the suspected path and a test of
it, and report what was tried". Without that answer the verifier can't decide either way. When
that criterion is the only one that failed and every check passed, the run asks a person at the
gate before the merge; otherwise it stops. Either way, a person has to step in.

The ready check doesn't hold a ticket for a missing answer, but it notes it.

## Timing and load

The queue keeps the machine busy: other runs, in this repo and others, share its cores. A
criterion that assumes an idle machine, or that piles on load without counting what's already
running, can't be met or does damage.

**A criterion that measures time** is one of two things:

- a by-hand check on a quiet machine, marked as in *By-hand checks*, with the line for what's
  enough when nobody can run it; or
- a check that says what's enough on a busy machine, for example "record the 1-minute load
  average next to each time, and compare like with like".

A criterion that asks for numbers in the PR ("the PR gives the time before and after") is planned:
the plan lists it with its command, and the PR carries the numbers under `## Measurements`.

"Measured with no other run going" alone can't be met while the queue runs.

**A criterion that needs load** states the load relative to the machine, counting what's already
running, for example "keep the 1-minute load average near 2× the core count". It never states a
number of extra processes to start: on a machine that is already busy, those come on top of
everything else. The verifier adds load only while the 1-minute average is under 2× the core
count, one process at a time, and leaves a criterion that needs more to a person.

- Before: "passes 20 runs in a row with the machine loaded, for example while 4 concurrent
  `run.sh` runs are going". The verifier started extra suites on a machine that was already
  busy; the load average reached 585 on 12 cores, every other run on the machine slowed down,
  and the step held the merge lane for over 40 minutes.
- After: "passes 20 runs in a row with the 1-minute load average near 2× the core count,
  counting what's already running".
- Before, from a downstream iOS repo: "the times before and after, measured with no other run
  on the Mac". The queue never left the Mac idle, so the verifier couldn't prove it and the
  merge failed.
- After: "the times before and after, each with the 1-minute load average recorded next to it,
  compared at similar load; if the difference is within the noise, a person times both on an
  idle Mac before the merge".

The ready check holds a ticket whose time criterion requires an idle machine with no line on
what's enough on a busy one and isn't marked as a by-hand check, or whose load criterion is a
number of extra processes.

## Reversals

A ticket that removes, forbids or narrows something the code does today names that behavior,
cites the issue or PR it came from, and says why it is being reversed. The ready check looks for
the origin in the history; a deliberate origin that the ticket doesn't cite holds it.

For example, runkon#270 said "`Completed`, `Cancelled` and `Stopped` can't be resumed", which
reversed runkon#256 ("Resume re-runs the stopping step") without citing it, and shipped a
regression.

## Blockers

When a ticket can't start until another one merges, add a GitHub "blocked by" link, not only
"Needs #N" in the text. The queue reads the links and holds a ticket until its blocker merges,
across repos too. It doesn't read the text.

```bash
gh api -X POST repos/<owner>/<repo>/issues/<n>/dependencies/blocked_by \
  -F issue_id=$(gh api repos/<owner>/<repo>/issues/<blocker> --jq .id)
```

`issue_id` is the blocker's REST id, not its number. Remove a link that no longer applies. Then
run a full ticket sync, and retry a ticket the queue already holds with `check_again`. Keep
naming the blocker in the body too, for people reading it.

## Repository rules

A repo can add rules of its own to the ready check in `.conductor/ready-check.md`. That file can
link this guide and add only the repo's own rules. A rule can only add a reason to hold a
ticket; it can't relax one of these.

## Checklist

- **Numbers and limits:** every number and name is settled, or the plan may choose.
- **Provable criteria:** the pipeline can do and show each criterion.
- **By-hand checks:** each is marked, with what counts as done when nobody can run it.
- **Investigations:** each says what counts as done when the failure doesn't reproduce.
- **Timing and load:** each time criterion says what's enough on a busy machine or is a by-hand
  check on a quiet one; each load criterion is relative to the cores, counting what's running,
  never a number of extra processes.
- **Reversals:** each names the behavior, its issue or PR, and why.
- **Blockers:** each is a "blocked by" link, and stale links are gone.
- **Repository rules:** the repo's `.conductor/ready-check.md` rules are met.
