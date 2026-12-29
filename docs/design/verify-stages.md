# Verify in stages

Design for [#4109](https://github.com/devinrosen/conductor-ai/issues/4109). Status: agreed with the owner on 2026-12-19. Parts 1 to 5 landed: part 3 (#4115, 0.39.0) runs the stages in `verify.wf`, build first, as below, part 4 (#4116, 0.39.0) skips a stage whose covered files haven't changed since it passed (decision 1), and part 5 (#4117, 0.39.0) runs the device stage once at the end of a review (decision 9).

Today `verify` runs every check of a repo in one script step, and one agent fixes whatever failed. Then everything runs again. This design runs the checks in stages, cheapest first. A stage that fails is fixed before a dearer one starts. A stage that passes calls no agent.

## What it costs today

Verify workflows from 2026-12-05 to 2026-12-19, in five repos:

| Repo | Verifies | First attempt failed | On lint alone | Minutes spent verifying again |
|---|---|---|---|---|
| conductor-ai | 404 | 84 | 19 | 271 |
| runkon | 104 | 27 | 11 | 11 |
| iOS app A | 92 | 21 | **21** | 110 |
| iOS app B | 84 | 12 | 0 | 225 |
| another Rust repo | 6 | 2 | 0 | 1 |

- **Time is the cost, not agents.** 144 `fix-verify` runs cost $31 together, about $0.21 and 25 seconds each. A passing verify calls no agent today either.
- **Lint has a cheaper agent already.** `lint-fix-impl` runs on Haiku and costs about $0.012, against $0.21 for `fix-verify` on Sonnet. It hardly ever runs (6 times in all), because verify finds the lint errors first.
- **Lint first helps some repos a lot and others not at all.** It would have saved app A nearly all of its 110 minutes. App B never failed on lint alone: its time goes to UI tests that fail and run again.

## The stages

| Stage | `verify.toml` today | Cargo repo | Fixed by |
|---|---|---|---|
| `verify-lint` | `lint` | fmt, clippy | `lint-fix-impl` (Haiku) |
| `verify-build` | `build` | build, `workflow validate` | `fix-verify` |
| `verify-test` | `test`, `[[test_when]]` | nextest, flaky rerun, pipeline script tests, smokes | `fix-verify` |
| `verify-device` | new: `device`, and `stage = "device"` on a `[[test_when]]` entry | empty | `fix-verify` |

**`verify-device` is for every check that needs something scarce:** a simulator, a phone, a GPU. The owner asked for this split on 2026-12-19. It goes by what a check needs, not by what kind of test it is. App A's unit tests run on a simulator too, so they belong here with its UI tests, and the simulator is taken once, for both. Tests that need no simulator stay in `verify-test`.

The stages are fixed, and a repo fills them. A repo that changes nothing keeps its checks in the first three, the step names are the same everywhere, and runkon needs no new feature. A stage with nothing to run passes at once.

```
do {
  script verify-build
  unless verify-build.has_failures {
    script verify-lint
    unless verify-lint.has_failures {
      script verify-test
      unless verify-test.has_failures { script verify-device }
    }
  }
  script verify                       // adds up the stages; runs no check itself
  if verify.has_failures {
    script verify-next                // picks one of the three below
    if verify-next.out_of_fixes { script fail-verify }
    if verify-next.lint_failed  { call lint-fix-impl; script fmt-fix-post-lint }
    if verify-next.check_failed { call fix-verify; script fmt-fix-pre-reverify }
  }
} while verify.has_failures
```

The loop has `max_iterations` as a backstop only. `verify-next` decides when to stop, below. It is a step of its own so that `verify` keeps its output (decision 5), which an override of the verify script writes.

The order is build first, as open point 1 below settled, and fixed in `verify.wf`: a workflow can't take its step order from `verify.toml`, so `conductor pipeline verify-config` warns when a repo's `[stages] order` differs, and that order applies only to a run of every stage in one step (merge-prepared's `verify`). Code that doesn't compile fails the build stage, so the lint stage sees only the linters' findings and the cheap agent never gets a compile error.

### Three cases

| Case | What runs |
|---|---|
| Everything passes | build, lint, test, device. No agent. |
| Only lint fails | build, lint ✗, lint fix (Haiku), build, lint, test, device |
| A UI test fails, and its fix breaks lint | build, lint, test, device ✗, fix, build, lint ✗, lint fix, build, lint, test, device |

The table first put lint before build; it follows open point 1's measurement since part 3.

## Decisions

### 1. After a fix, start again at the first stage, and skip what still holds

A stage that passed is remembered with a fingerprint of the files it covers. On the next round it is skipped when the fingerprint is the same, and its result says so. A `[[test_when]]` entry covers its `paths`. The other stages cover every file that counts as code. A file that no rule mentions counts as covered, so a doubt runs the check.

The last commit has then passed every stage, or has the same covered files as a commit that did. `tested_sha` names that commit, as today.

Turned down: carrying on from the stage that failed. It is faster, but a fix for a UI test could leave a lint or unit test failure in the PR.

### 2. Three fixes for a whole verify, and only while it gets better

One limit for the sequence, not one for each stage. A lint fix counts separately, at most 2, because it costs a few seconds and must not use up the attempts for a real failure.

`verify-progress`'s rule stays: no further fix when the same stage fails with the same list, or with a longer one. Getting to a later stage counts as progress.

### 3. Stop at the first stage that fails, but finish that stage

Every check inside the stage runs, so the agent sees all lint errors, or all failing unit tests, at once. Later stages wait.

The price: 24 of the 146 first failures had more than one kind of check failing, and those may need one more fix. At $0.21 and 25 seconds, that is less than a repeated slow stage.

### 4. Pools go to the stage that needs them

`[step_pools]` already works by step name, so a repo with one simulator writes:

```toml
[step_pools]
verify-device = "simulator"
```

Lint, the build and the plain tests then hold no simulator. The old `verify = "simulator"` would hold one for the step that adds up the results, and no longer for the tests, so a repo changes this line, and names its device checks, when it moves to the new base. `conductor workflow validate` warns about it.

### 5. The `verify` step keeps its name and its output

It merges the stages' results into the shape that `verify.sh` gives now: `passed`, `checks`, `smokes`, `failures`, `failure_count`, `leaky`, `fix_checks`, `tested_sha`. So these don't change: the PR body, `verified-sha`, the skip in `verify-and-merge`, the `hook_verify_*` values and `fix-verify`'s brief.

The check of the real database's schema runs around every stage, not once around all of them.

### 6. One command, called by stage

The checks run in one Rust command, `conductor pipeline verify --stage <name>` (#4114), and `verify.sh` becomes a short script that calls it. It is not split into four commands, because the plan, the config, the failure lists and the logs are shared. Run without `--stage`, it runs every stage in order and stops at the first that fails. `--summary` merges the stages' kept results into the `verify` step's result (decision 5).

It was going to stay a shell script, since the time goes to the builds and tests, not to verify itself. What moved it is the parsing: `verify.sh` read every tool's output with `grep`, `sed` and `awk`, and needed eight fixes since November, most of them in that text handling. In Rust each command gets a clean environment, its own process group, a time limit and bounded output, and its output is read by a reader (`nextest`, `cargo` or `exit-code`) with unit tests. The outputs of the shell script were recorded before it was replaced, and a fixture test compares the new results with them.

A repo can still replace the `verify` script, in any language, as long as its result fits `pipeline/verify-result.schema.json` and names its stage ([pipeline/README.md](../../pipeline/README.md#the-verify-scripts-contract)).

### 7. What goes away

- **`lint-fix` after verify** in `ticket-to-pr`, `iterate-pr` and `quick-fix-pr`: `verify-lint` does its work. `iterate-pr` keeps it after a rebase.
- **`precheck-tests`** moves into `verify-build`, which compiles every test target. Its check for unaccepted snapshots moves with it.
- **`fmt-fix` before verify** stays. It is what keeps most lint errors from ever reaching an agent.

### 8. A repo with its own `verify.wf` is not affected

It replaces the whole workflow, as now. What callers rely on doesn't change: success means that the checks pass and the fixes are committed.

### 9. After review fixes, the device stage runs once, at the end

Today every review round runs the whole verify. Since 2026-12-05:

| | Verifies with UI tests before the PR | failed on them | After review fixes | failed on them |
|---|---|---|---|---|
| App A | 11 (155 min) | 0 | 6 (77 min) | 0 |
| App B | 30 (475 min) | 11 | 22 (319 min) | 5 |

- **Before the PR opens:** all four stages. App B's failures there are too many to send to reviewers.
- **After each round of review fixes:** lint, build and test only.
- **When the review approves:** `verify-device` once, if any file it covers changed since it last passed. If it fails, the fix is verified and goes through one more incremental review, as any new commit does.

The PR is approved and merged only after `verify-device` passed on its last commit, or on one with the same covered files. A push in between says in the PR body which commit the device stage last passed on.

Where each piece runs (#4117):

- **The runner.** `conductor pipeline verify --stage device --defer` (verify.sh's `VERIFY_DEFER`) runs nothing when a file the stage covers changed since it last passed. It reports the stage `deferred`, a pass, with the commit it last passed on and the `device_pending` marker, and keeps no record, so nothing later counts it as a pass. With nothing to run, or no covered change, it behaves as without the flag. One mode answers both "defer this round" and "is it still pending", so the two can't disagree.
- **Review rounds.** `verify.wf` has a `defer_device` input, passed to `verify-device` as `VERIFY_DEFER`. `iterate-pr` and `quick-fix-pr` set it for the verify after review fixes; the verify before the PR leaves it out. The summary keeps `deferred`, and the PR body's `## Verification` names the commit the stage last passed on. Deferring in the runner, not with a branch in `verify.wf`, keeps the summary's device result and the rule that each condition reads a step of the same round.
- **The approval.** `verify-at-approval.wf` runs `device-pending.sh`, and when the stage is pending, the whole `verify.wf`: after a device fix the loop starts again at build (decision 1), and the unchanged stages skip themselves. A fix is pushed from a step named `push`. A pass with nothing to push is recorded in the PR body's `## Verification` for the PR's head (`update-pr-smokes.sh` with `ONLY_PR_HEAD`, only on a clean tree whose HEAD is the PR's head on GitHub, #4412), so `prepare-merge`'s `acceptance-checks` doesn't run the same checks again. In `iterate-pr`, which calls it at the end of a cycle that pushed nothing, that push makes the loop go round again, and the next cycle reviews the fix incrementally. `quick-fix-pr` has no loop, so the child reviews the fix itself.
- **Before the merge.** `prepare-merge` runs `device-pending` before the acceptance verification and, when the stage is pending, `verify-at-approval` with its review, then waits for the checks and rechecks readiness with no second round, so a blocking finding on a fix refuses. That covers a commit a person pushed by hand. `merge-prepared` already runs the stage again only when the base merge changed files it covers (decision 1).
- **`verify-and-merge` runs the stage rather than refusing the PR.** Refusing would stop the PR for a person over work the pipeline can do itself. `prepare-merge` runs before the gate and off the merge lane, and `verify-device` holds the repo's simulator pool, so the run costs the queue no merge time.
- **A repo without device checks** never defers and never has the stage pending; it gets one `device-pending` step that only plans.
- **A smaller check before the PR opens (#4470).** A device `[[test_when]]` entry may set `run_early`. `ticket-to-pr`'s first verify passes `verify.wf`'s `early_device` input, which `verify-device` passes on as `VERIFY_EARLY` (`--early`), and the entry runs `run_early` in place of `run`, as check `test_when (early): <command>`. The early pass is not a pass of the stage: it is reported as `deferred` with an `early:` note and `device_pending`, and keeps no record and no memo, so `verify-at-approval` runs `run` once, also when the review changed nothing. A failure goes through the fix loop as any other, and the next round runs `run_early` again. Every other caller leaves the input out, so `prepare-merge` and `merge-prepared` never merge without a pass of `run`.

Turned down: **a hook after verify.** A hook's failure would need its own fix loop, and the fix would have to go back through lint, build and tests, which the stages already do. Also turned down: **the device stage only at the end.** It saves more, but reviewers would read code that doesn't work, 11 times out of 30 in app B.

## Still open

1. **The order of lint and build in cargo repos.** Closed by part 2's measurement: **build first** is the default `[stages] order`. Clippy and the build compile separately, so clippy first is not cheaper. `scripts/measure-verify-order.sh` timed both orders on conductor-ai at one commit, each in a scratch `CARGO_TARGET_DIR` (cold: empty, warm: after a touch of one source file), on a 12-core machine:

   | Order | Cold | Warm | Highest 1-minute load (cold, warm) |
   |---|---|---|---|
   | lint first (clippy, then build) | 69 s (clippy 35, build 34) | 23 s (clippy 18, build 5) | 9.08, 9.97 |
   | build first (build, then clippy) | 65 s (build 35, clippy 30) | 24 s (build 5, clippy 19) | 10.25, 7.68 |

   The rule agreed for the measurement was that the faster total wins and a tie goes to lint first. Build first took 89 s in all, lint first 92 s. The load stayed below the core count, but other queue runs shared the machine, and the 3 s between the totals is within that noise. `sccache` was on (the user's `rustc-wrapper`), so "cold" means an empty target directory with a warm compiler cache, not a first build on a new machine. A person can re-measure on a quiet machine with the same script, and a repo can choose its own order with `[stages] order`. In the two Rust repos 30 of 111 first failures were clippy or fmt alone; with build first they are still found before any test runs.
2. **App B's failing UI tests.** Decision 9 runs them less often, but a failing suite still costs a whole rerun. Running only the tests that failed, then the whole suite once at the end, might. That is a design of its own.

A better order suggested from recorded step times can come later. Conductor would suggest it and not apply it.

## What it saves

| | Per two weeks, at December's rate |
|---|---|
| App A | up to 110 minutes, and $4 of its $4.66 in fixes; part of 77 more from decision 9 |
| conductor-ai | up to 59 of 271 minutes |
| runkon | about 5 minutes |
| App B | part of 319 minutes, from decision 9: the rounds before the last |

Also, the simulator is free during lint and builds, and the app and the TUI show which check is running. Those need no estimate.

## Parts

1. [#4113](https://github.com/devinrosen/conductor-ai/issues/4113): **Run the existing `lint-fix` first in `verify.wf`.** One call there covers every workflow that calls verify, and no caller gets two steps with one name. It already runs a repo's own lint commands, and fixes with the cheap agent. This gives most of the time saved, with no new code.
2. [#4114](https://github.com/devinrosen/conductor-ai/issues/4114): **`conductor pipeline verify --stage`,** with the results of each stage kept for the `verify` step, and the measurement for open point 1.
3. [#4115](https://github.com/devinrosen/conductor-ai/issues/4115): **The staged `verify.wf`,** with the limits on fixes, and without `precheck-tests` and the later `lint-fix`.
4. [#4116](https://github.com/devinrosen/conductor-ai/issues/4116): **Skip stages whose files haven't changed.**
5. [#4117](https://github.com/devinrosen/conductor-ai/issues/4117): **The device stage once per review,** in `iterate-pr` and `quick-fix-pr`, and before the merge in `prepare-merge` (decision 9).
6. **Downstream repos** name their device checks, and move `[step_pools]` to `verify-device`.

## Compiling fewer times (#4205)

For a Rust change in conductor-core the runner used to build conductor-core about five ways: `cargo build` (no dev-dependency features), `cargo test --workspace --no-run` (`test targets compile`), the snapshot run `cargo test -p conductor-cli --test …`, clippy, and `cargo nextest run -p conductor-core`. With resolver 2 each `-p` call resolves features for its own packages, so the snapshot run and nextest rebuilt conductor-core and its test harness instead of reusing the test-target build.

What changed:

- **The test-target build is the compile check** of any run that tests crates. A failure records the first errors and skips the later checks with `not run: test targets don't compile`.
- **The test calls reuse it.** The snapshot run (now one call), nextest and the flaky reruns run `--workspace` with the same `--features` (every `[features]` entry as `<crate>/<feature>`). nextest still makes one call per crate, `-E 'package(<crate>)'`, recorded as `cargo nextest -p <crate>`. Its summary is unchanged: nextest drops the other packages' binaries before listing, so they aren't counted as skipped (`4415 tests run: … 0 skipped` both ways).
- **`cargo build` runs only for what the tests don't build:** `cargo build --bin conductor` before validate and the smokes when the conductor is `cargo run --bin conductor`, or the whole workspace when nothing else compiled the code.

`scripts/measure-verify-cargo.sh` measured it on conductor-ai at the change's commit, with a comment line added to one file in `conductor-core/src/queue/`, on a 12-core machine with `sccache` on. Each binary ran verify twice cold (empty target dir) and twice warm (the same file changed again), before and after taking turns, each run started below the core count. Seconds, median of two runs:

| Check | Before cold | After cold | Before warm | After warm |
|---|---:|---:|---:|---:|
| cargo build | 35.5 | – | 19.0 | – |
| test targets compile | 50.0 | 43.0 | 52.0 | 37.5 |
| pending snapshots | 108.0 | 6.0 | 97.5 | 5.0 |
| cargo fmt | 1.0 | 1.0 | 1.5 | 1.0 |
| cargo clippy -p conductor-core | 25.5 | 19.5 | 25.0 | 24.0 |
| cargo nextest -p conductor-core | 51.5 | 30.0 | 97.0 | 38.0 |
| **Total** | **271.5** | **99.5 (−63%)** | **292.0** | **105.5 (−64%)** |

Other queue runs shared the machine: the 1-minute load at the start of the runs was 6.4 to 11.6, so each number carries several seconds of noise, but the drop is far larger than that. With `sccache` on, "cold" means an empty target dir with a warm compiler cache, which is why cold runs aren't slower than warm ones here. One conductor-core test (`notify::tests::repo_hooks_tests::a_failed_load_is_reused_until_its_retry_deadline_then_reloaded`) failed in the scratch worktree in both the before and the after runs; it doesn't affect the timings.

The options, as the ticket numbers them:

1. **Skip the separate `cargo build`: kept.** It saved 19 to 36 s, and the snapshot run and nextest stopped rebuilding (pending snapshots 108 → 6 s, nextest 52 → 30 s cold). What goes: nothing builds conductor-core without its dev-dependency features any more on a Rust change without validate, so code that uses a `test-helpers`-only item outside `cfg(test)` is caught by the bin build, CI or the install.
2. **Clippy sharing work with the test build: dropped, no code.** Clippy compiles check metadata through clippy-driver and can't reuse rustc's build. It took 17 s right after the test-target build, and 19.5 to 25.5 s in the table, before and after alike.
3. **One nextest call for every crate: measured, not adopted here.** With the build warm, the two per-crate calls for conductor-core and conductor-cli took 73 s (28 + 45), one call with `-E 'package(conductor-core) | package(conductor-cli)'` 55 s (−25%). The per-crate calls no longer compile anything, so the gain is from running both crates' tests in one pool, and it only applies to a change that tests several crates (a `.conductor/` change, `Cargo.lock`). One sample under load, and it needs one log split by package into per-crate lines, summaries and failures, with no per-crate time. Left for a follow-up ticket with a quieter measurement.
