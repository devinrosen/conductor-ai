# conductor pipeline

<!-- Generated from the clap definitions: don't edit. Run `cargo run --bin gen-cli-docs` instead. -->

```text
Shared pipeline tooling: compare a repo's .conductor/ with conductor's own

Usage: conductor pipeline <COMMAND>

Commands:
  drift              Compare a repo's .conductor/ (workflows, scripts, agents, prompts, schemas, tests) with conductor-ai's pipeline base, listing unchanged copies, overrides, missing and repo-only files
  fetch              Download a released pipeline base into ~/.conductor/pipeline-base/<version>/, verifying its SHA-256. A version already cached is used without the network
  bump               Move a registered repo to a newer pipeline base and open the PR
  smoke              Validate and smoke every registered repo that pins a pipeline base against an unreleased base, before releasing it (#3594)
  verify-config      Parse and validate a repo's .conductor/verify.toml, the settings of the pipeline's verify, lint, smoke and detect scripts, and print them (#3705)
  verify-plan        Decide which checks the pipeline's verify.sh runs for the current change and print the plan as JSON (#3706)
  verify             Run the checks that gate a PR, in stages, and print the result as a FLOW_OUTPUT block (#4114)
  device-on-base     Say whether the merge of the PR checked out here may leave its device suites to the base branch, and print the answer as one JSON object (#4492)
  acceptance-checks  Run the checks of verify.toml that haven't run on this commit yet, before the acceptance verification, and print the result as one JSON object (#4364)
  quick-check        Run the quick check of a review fix, for a repo with `checks_after_review = "quick"` in verify.toml, and print the result as one JSON object (#4367)
  verify-result      Check a verify result against pipeline/verify-result.schema.json, for a repo's override of the verify script (#4114)
  changed            Match changed paths against globs, or against the repo's declared reviewers, and print the result as one line of JSON (#3899)
  review-state       Aggregate the review swarm's outputs and print the review-aggregator result as one line of JSON (#3707), as aggregate-reviews.sh's FLOW_OUTPUT
  posted-reviews     Read the conductor reviews of a PR from what `gh` returned, and print them as one line of JSON (#4125)
  review-body        Build what `submit-review` posts on a PR, and print it as one line of JSON (#4729)
  review-result      Check what `submit-review` printed against pipeline/review-result.schema.json, for a repo's override of the script (#4729)
  review-scope       Decide what the next review of a PR covers, or that an earlier one can be reused, and print it as one line of JSON (#4125)
  pr-facts           Collect the facts about the PR checked out here that decide whether it can merge, and print them as one line of JSON (#4730)
  pr-ready-check     Hold the decision of the merge check's rules against the floor that no repo can change, and print the decision that counts as one line of JSON (#4126)
  hook-context       Print the caller values a non-review hook receives as one line of JSON (#3707), as hook-context.sh's FLOW_OUTPUT
  commit-message     Print the squash commit message for a PR (#3708), for verify-and-merge's squash-merge.sh
  pr-body            Print the PR description built from the engine's prior_contexts (#3708), for pr-body.sh, or splice a `## Smokes` or `## Verification` section into an existing PR body
  removed-tests      List the tests a PR removes, renames, moves or flips (#3986), for review-pr's detect-removed-tests step
  review-acceptance  Say whether a person accepted a review's blocking findings at iterate-pr's review stop (#3853) or pushback gate (#3865), or at prepare-merge's merge gate (#4301), as one line of JSON
  accepted-tests     Say which of a PR's removed or flipped tests a person accepted (#4312), as one line of JSON
  schema-versions    Print the database schema versions this conductor supports, one per line (#4110), for lib-branch-home.sh
  schema             Print the JSON Schema of a settings file, as this conductor reads it (#4425)
  help               Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help
```

## conductor pipeline drift

```text
Compare a repo's .conductor/ (workflows, scripts, agents, prompts, schemas, tests) with conductor-ai's pipeline base, listing unchanged copies, overrides, missing and repo-only files.

The reference is the git ref given with --base, else the base pinned in the repo's .conductor/pipeline.toml (fetched on first use), else the installed version's tag.

Exit status: 0 with no drift, 2 when there are overrides or missing files, 1 on an error. Without --repo it compares the git repo of the current directory and needs no database.

Usage: conductor pipeline drift [OPTIONS]

Options:
      --repo <REPO>
          Registered repo slug (default: the git repo of the current directory)

      --base <BASE>
          conductor-ai git ref to compare with (default: the repo's pinned base, else the installed version's tag, vX.Y.Z)

      --since <SINCE>
          Released base version X.Y.Z to compare the base's own copies with: overrides whose base copy changed since then are marked and listed first, with the base's diff (fetched like a pin)

      --json
          Print JSON instead of text

  -h, --help
          Print help (see a summary with '-h')
```

## conductor pipeline fetch

```text
Download a released pipeline base into ~/.conductor/pipeline-base/<version>/, verifying its SHA-256. A version already cached is used without the network.

The version defaults to the base pinned in .conductor/pipeline.toml of --repo or of the git repo of the current directory. Needs no database unless --repo is given.

Usage: conductor pipeline fetch [OPTIONS] [VERSION]

Arguments:
  [VERSION]
          Base version, X.Y.Z (default: the repo's pin)

Options:
      --repo <REPO>
          Registered repo slug whose pin to use (default: the git repo of the current directory)

      --force
          Download again even when the version is cached

      --json
          Print JSON instead of text

  -h, --help
          Print help (see a summary with '-h')
```

## conductor pipeline bump

```text
Move a registered repo to a newer pipeline base and open the PR.

In a conductor worktree (chore-pipeline-base-X-Y-Z, from --from or the repo's default branch) it rewrites the pin in .conductor/pipeline.toml, fetches the base and deletes every repo file identical to it, and every unchanged copy of the old base (listed separately; --keep-stale keeps those as overrides marked stale). A deleted path named under .github/ is reported as a warning. Overrides that remain are listed with their line counts and never deleted; those whose base copy changed between the old pin and the new one are marked "base changed since your pin" and listed first, with the base's diff. It then runs `workflow validate --all` and the dry-run smokes of ticket-to-pr, iterate-pr, review-pr, quick-fix-pr and verify-and-merge. Any failure stops before the commit, push and PR, leaving the changes in the worktree. Otherwise it commits .conductor/, pushes and opens a PR listing the deleted files, the overrides kept, the checks and `## Smokes`, and the release notes of every version skipped.

Without --ticket, the smokes of ticket-to-pr and quick-fix-pr use the repo's most recent known ticket (open first), without linking or closing it; a repo with no known tickets skips them. A smoke whose required input has no value is skipped, not failed. --dry-run only prints what would be deleted and kept, without a worktree or any check.

Exit status: 0 when the PR was opened (or --dry-run), 1 on an error or a failed check.

Usage: conductor pipeline bump [OPTIONS] <VERSION>

Arguments:
  <VERSION>
          Base version to move to, X.Y.Z (must be newer than the repo's pin)

Options:
      --repo <REPO>
          Registered repo slug (default: the registered repo of the current directory)

      --ticket <TICKET>
          Conductor ticket ID: links the worktree, so the smokes find their ticket, and adds its number to the PR title and a Closes line (GitHub issues of the repo). Without it the smokes use the repo's most recent known ticket

      --from <FROM>
          Branch the worktree starts from and the PR targets (default: the repo's default)

      --dry-run
          Print what would be deleted and kept; no worktree, checks or PR

      --keep-stale
          Keep repo files identical to the old base (but not the new one) as overrides instead of deleting them

      --json
          Print JSON instead of text

  -h, --help
          Print help (see a summary with '-h')
```

## conductor pipeline smoke

```text
Validate and smoke every registered repo that pins a pipeline base against an unreleased base, before releasing it (#3594).

--base-dir is an unpacked scripts/release/package-base.sh output (scripts/release/smoke-downstream.sh builds one from a branch and calls this). For each registered repo whose default branch pins a base (conductor-ai itself excluded), it creates a throwaway conductor worktree (chore-base-smoke-<commit>) from the default branch and runs `workflow validate --all` and the dry-run smokes of ticket-to-pr, iterate-pr, review-pr, quick-fix-pr and verify-and-merge there with CONDUCTOR_PIPELINE_BASE_DIR set, so the base layer is the unreleased one whatever version the repo pins. The worktree is deleted afterwards and never pushed.

Without --ticket, the ticket smokes use each repo's most recent known ticket; a repo with none skips them. A repo without a pin is skipped.

Exit status: 0 when every check passed or was skipped, 1 when any failed.

Usage: conductor pipeline smoke [OPTIONS] --base-dir <DIR>

Options:
      --base-dir <DIR>
          Unpacked pipeline base to test (holds .conductor/pipeline-base.toml)

      --repo <SLUG>
          Registered repo slug to smoke (repeatable; default: every repo that pins a base)

      --ticket <TICKET>
          Conductor ticket ID for the ticket smokes (needs exactly one --repo)

      --keep-worktrees
          Keep each throwaway worktree instead of deleting it

      --json
          Print JSON instead of text

  -h, --help
          Print help (see a summary with '-h')
```

## conductor pipeline verify-config

```text
Parse and validate a repo's .conductor/verify.toml, the settings of the pipeline's verify, lint, smoke and detect scripts, and print them (#3705).

`--format sh` prints the `VC_*` shell assignments that `vc_load` in lib-verify-config.sh evals; `--format json` prints the same settings as JSON. A missing file prints the defaults. Reads no database and no conductor config.

Exit status: 0, or 1 on a config error, printed on stderr as `<file>:<line>: <message>` (`<file>: <message>` for a rule about the whole file).

Usage: conductor pipeline verify-config [OPTIONS]

Options:
      --repo <DIR>
          Directory whose .conductor/verify.toml to read (default: the current directory)

      --file <PATH>
          The config file to read instead, named as given in the output and errors

      --format <FORMAT>
          Output format

          Possible values:
          - sh:   `VC_*` shell assignments, single-quoted, for `eval`
          - json: The settings as JSON

          [default: sh]

  -h, --help
          Print help (see a summary with '-h')
```

## conductor pipeline verify-plan

```text
Decide which checks the pipeline's verify.sh runs for the current change and print the plan as JSON (#3706).

The changed files are the diff against the merge base with the base branch plus the untracked files (or `--paths`). The plan names the crates to test and lint, whether `cargo build`, `workflow validate`, the dry-run smokes (with the workflows and their callers), the pipeline script tests and the `[commands]` run, or the message when nothing needs checking. A failed diff is not an error: the plan has `"unknown_diff": true` and checks everything. Warnings go to stderr. Reads no database and no conductor config.

Exit status: 0, or 1 on a verify.toml error or when the crates can't be resolved, printed on stderr.

Usage: conductor pipeline verify-plan [OPTIONS]

Options:
      --repo <DIR>
          The repo or worktree root (default: the current directory)

      --file <PATH>
          The verify.toml to read instead of <repo>/.conductor/verify.toml, named as given

      --base <REF>
          The base branch (default: $FEATURE_BASE_BRANCH, else main)

      --paths <FILE>
          Read the changed paths, one per line, from FILE (`-`: stdin) instead of git

      --smokes-only
          Print only the smoke targets ({smokes, smoke_skips}); resolves no crates

      --format <FORMAT>
          Output format

          Possible values:
          - json: The plan as one line of JSON

          [default: json]

  -h, --help
          Print help (see a summary with '-h')
```

## conductor pipeline verify

```text
Run the checks that gate a PR, in stages, and print the result as a FLOW_OUTPUT block (#4114).

The pipeline's verify.sh calls it. The checks are the ones `pipeline verify-plan` picks for the change, grouped into four stages: lint (cargo fmt and clippy, or the `lint` commands), build (cargo build, the test targets' compile, pending insta snapshots and workflow validate, or the `build` command), test (nextest per crate, the flaky-test rerun, `[[test_when]]` suites, the workflow smokes and the pipeline script tests, or the `test` commands) and device (the `device` commands and `[[test_when]]` entries with `stage = "device"`).

`--stage` runs one stage. Without it every stage runs in verify.toml's `[stages] order` and the run stops at the first that fails. Each stage's result is kept in the worktree's git directory for the commit, and `--summary` merges the kept results (or the `verify-<stage>` steps' results in $PRIOR_CONTEXTS, or the file $PRIOR_CONTEXTS_FILE names) into one, as a run without `--stage` gives it. Commands run with the engine's CONDUCTOR_* and FLOW_* variables removed (except those that `queue pool run` finds its run's places with), stdin closed, in their own process group, with `[stages] timeout` or their own time limit. SIGTERM, SIGINT and SIGHUP end the running command's process group and exit 143.

Reads verify.toml and git; never opens the conductor database except read-only, for the schema tripwire around each stage.

`--defer` (with `--stage device`) leaves the device stage for the end of a review: when a file it covers changed since it last passed, nothing runs and the stage is reported as `deferred`, a pass, with the `device_pending` marker. iterate-pr and quick-fix-pr defer it after review fixes; it runs once when the review approves (#4117).

`--early` (with `--stage device`) runs the early device check: a matched `[[test_when]]` entry with `run_early` runs that in place of `run`, as `test_when (early): <command>`. The stage is then not a pass of the stage: it keeps no record, and when it passes it is reported as `deferred` with the `device_pending` marker, so the full `run` still runs at approval. ticket-to-pr's first verify asks for it (#4470).

`--passed-suites` names the `[[test_when]]` suites an earlier step of the same workflow run passed: merge-prepared's merged-base-suites passes its `suites_passed_record` (#4410). A matched suite named there is reported as passed, "passed in <step> on <commit>", without running again, but only when the record's head is the commit under test, the tree is clean and its run is $CONDUCTOR_WORKFLOW_RUN_ID. Otherwise every suite runs, with a warning. Nothing else is skipped.

`--device-on-base` (without `--stage`, or with `--stage device`) leaves the device stage to the base branch when the queue runs it there: when `pipeline device-on-base` would say so for `--base`, nothing runs and the stage is reported as `on_base`, a pass, with the commit the device suites last passed on for the PR. It keeps no record. Otherwise the stage runs, with a warning saying why. merge-prepared's verify asks for it (#4492).

`--before-pr` (without `--stage`, or with `--stage test`) marks ticket-to-pr's first verify and its fix rounds (#4773). With `script_tests_before_pr = "near"` in verify.toml the pipeline script tests run only the files nearest to the change, as the check `pipeline script tests (near)` with the summary `N near files passed; M left to CI`, and the test stage keeps no memo, so a later verify runs them all. Without the setting it changes nothing.

Exit status: 0 with a result, whether or not the checks passed; 1 when `--summary` reads a stage result that doesn't fit pipeline/verify-result.schema.json; 2 for `--defer` or `--early` without `--stage device`, `--early` with `--defer`, `--device-on-base` with another stage, `--defer`, `--early` or `--summary`, or `--before-pr` with another stage, `--defer`, `--device-on-base` or `--summary`; 143 when cancelled.

Usage: conductor pipeline verify [OPTIONS]

Options:
      --stage <STAGE>
          Run only this stage's checks

          Possible values:
          - lint:   fmt and clippy, or the `lint` commands
          - build:  The build, test targets' compile, pending snapshots and validate
          - test:   Tests, the flaky rerun, `[[test_when]]`, smokes and script tests
          - device: The `device` commands and `stage = "device"` suites

      --summary
          Merge the stages' kept results for HEAD instead of running anything

      --defer
          With `--stage device` only: when a file the stage covers changed since it last passed, don't run it; report it as `deferred` (a pass) with the commit it last passed on and the `device_pending` marker, and keep no record (#4117)

      --early
          With `--stage device` only, not with `--defer`: a matched `[[test_when]]` entry with `run_early` runs that in place of `run`; the stage then keeps no record and, when it passes, is reported as `deferred` with the `device_pending` marker (#4470)

      --device-on-base
          Not with `--defer`, `--early`, `--summary` or a stage other than device: when the queue runs the device suites on the base branch (`[queue.branch_suites]`) and they passed on the PR's own changes, report the device stage as `on_base` without running it, and keep no record (#4492)

      --before-pr
          Not with `--summary`, `--defer`, `--device-on-base` or a stage other than test: ticket-to-pr's first verify. With `script_tests_before_pr = "near"` in verify.toml, run only the pipeline script tests near the change and leave the rest to CI, and keep no memo of the test stage (#4773)

      --passed-suites <JSON>
          The `[[test_when]]` suites an earlier step of this run passed, as JSON `{"run", "step", "head", "suites"}` (merged-suites.sh's suites_passed_record): each matched one is reported as passed without running, when `head` is HEAD, the tree is clean and `run` is $CONDUCTOR_WORKFLOW_RUN_ID (#4410)

      --base <REF>
          The base branch (default: $FEATURE_BASE_BRANCH, else main)

      --repo <DIR>
          The repo or worktree root (default: the current directory)

      --config <PATH>
          The verify.toml to read (default: $VERIFY_CONFIG, else <repo>/.conductor/verify.toml)

  -h, --help
          Print help (see a summary with '-h')
```

## conductor pipeline device-on-base

```text
Say whether the merge of the PR checked out here may leave its device suites to the base branch, and print the answer as one JSON object (#4492).

The pipeline's device-on-base.sh calls it in prepare-merge and merge-prepared. It says yes only when all of these hold: `[queue.branch_suites]` in the registered checkout's .conductor/pipeline.toml (never the PR's own tree) matches `--base`; a full device run passed on the PR's own changes (verify's kept device pass; an early check doesn't count); no file in `--proof-files` is covered by the device stage; the tree is clean; and every commit since that pass on HEAD's first-parent line is a clean merge of origin/<base> (`git merge-tree --write-tree`, git 2.38) or touches no path the device stage covers. Any doubt says no.

The object has `on_base`, `reason`, `passed_on` (the commit the device suites last passed on), `merges_between_runs`, `runs_only_at_release`, `base_pattern` and `note`, the text the merge's steps show when `on_base` is true. Reads verify.toml, the pipeline.toml and git; no database.

Exit status: 0 with an answer, yes or no; 1 when `--proof-files` can't be read.

Usage: conductor pipeline device-on-base [OPTIONS] --base <REF>

Options:
      --base <REF>
          The PR's base branch

      --proof-files <FILE>
          A file with the files of the tests the PR lists as proof of its criteria, one a line

      --repo <DIR>
          The repo or worktree root (default: the current directory)

      --config <PATH>
          The verify.toml to read (default: $VERIFY_CONFIG, else <repo>/.conductor/verify.toml)

  -h, --help
          Print help (see a summary with '-h')
```

## conductor pipeline acceptance-checks

```text
Run the checks of verify.toml that haven't run on this commit yet, before the acceptance verification, and print the result as one JSON object (#4364).

The pipeline's acceptance-checks.sh calls it. The checks, their names, readers and time limits are the ones of `pipeline verify`, planned for the change's own diff plus the files changed since `--since`. A check is not run when `--evidence` says that verify passed it, or CI ran it, on exactly HEAD; a crate's tests are compared one by one with the tests CI passed, and only the others run. Files that are unchanged since a pass on another commit don't count.

Nor is a check run that an earlier step ran and passed on exactly HEAD in this worktree, with the same scope, conductor version, verify.toml and pipeline scripts (#4706). In a workflow step ($CONDUCTOR_STEP and $CONDUCTOR_WORKFLOW_RUN_ID), a check that ran and passed is kept for that in `<git dir>/conductor-verify/<sha>/checks.json`. Both need a tree without changed or untracked files.

`--part checks` runs every stage but device, in verify.toml's `[stages] order`, and names the checks the device part would run in `device_left`; `--part device` runs the device stage. The run stops at the first stage that fails; the checks after it are `not_run`. `--list` runs nothing and names the checks that would run in `left`.

Each entry of `checks` has its name, stage, status, summary, the commit it is for, where the result comes from (`ran`, `verify`, `earlier_step` with its `step` and `run_id`, or `ci`), why it ran or was skipped and, for a failure, the failing tests and the start of the output.

With `--proof-tests`, `proof_tests` has each test of that list with its state on HEAD and why: `missing`, `failed`, `passed`, `not_run` (it exists, but no check of this part ran it) or `unclear` (nothing says whether a check that ran included it) (#4365).

Exit status: 0 with a result, whether or not the checks passed; 1 when verify.toml or the repo can't be read; 143 when cancelled.

Usage: conductor pipeline acceptance-checks [OPTIONS] --part <PART>

Options:
      --part <PART>
          Which stages to run

          Possible values:
          - checks: Every stage but device
          - device: The device stage

      --base <REF>
          The base branch (default: $FEATURE_BASE_BRANCH, else main)

      --since <SHA>
          The head before a base merge: the files changed from it to HEAD count as changed too

      --evidence <FILE>
          The JSON file saying what already ran on HEAD (default: none, every check runs)

      --proof-tests <FILE>
          The JSON file with the tests the PR lists as proof, as [{"file": …, "name": …}]

      --list
          Run nothing; print which checks would run

      --repo <DIR>
          The repo or worktree root (default: the current directory)

      --config <PATH>
          The verify.toml to read (default: $VERIFY_CONFIG, else <repo>/.conductor/verify.toml)

  -h, --help
          Print help (see a summary with '-h')
```

## conductor pipeline quick-check

```text
Run the quick check of a review fix, for a repo with `checks_after_review = "quick"` in verify.toml, and print the result as one JSON object (#4367).

The pipeline's quick-check.sh calls it. It runs the checks of `pipeline verify` that find most mistakes of a small fix: the test targets compile, `cargo fmt`, clippy for the change's crates, the tests near the files changed since `--since`, and the rerun of the tests changed since then for flakiness. CI runs the full tests.

A changed file names its tests by its place: `src/a/b.rs` the tests under `a::b::`, `tests/x.rs` its own, a path under a `[path_tests]` key that key's filters. A document names none. For any other file, a changed Cargo.toml, Cargo.lock, build script or migration, or in a repo with `[commands]`, nothing runs and `mode` is `full`, with the `reason`: run `pipeline verify`.

The result has `mode` (`quick` or `full`), `reason`, `head`, `passed`, `checks`, `failures` and `context`. It is no verify result: nothing is kept, and no later check is skipped because of it.

Exit status: 0 with a result, whether or not the checks passed; 1 when verify.toml or the repo can't be read, or the repo's CI can't stand in for the full tests; 143 when cancelled.

Usage: conductor pipeline quick-check [OPTIONS] --since <SHA>

Options:
      --since <SHA>
          The last reviewed commit: the files changed since it are the fix

      --base <REF>
          The base branch (default: $FEATURE_BASE_BRANCH, else main)

      --repo <DIR>
          The repo or worktree root (default: the current directory)

      --config <PATH>
          The verify.toml to read (default: $VERIFY_CONFIG, else <repo>/.conductor/verify.toml)

  -h, --help
          Print help (see a summary with '-h')
```

## conductor pipeline verify-result

```text
Check a verify result against pipeline/verify-result.schema.json, for a repo's override of the verify script (#4114).

Reads the result on stdin, as a FLOW_OUTPUT block or as JSON. `check` exits 1 with a message naming the script the step runs (`verify`, found as a workflow's `run` finds it), its layer (repo or base) and the first field that doesn't fit. With `--stage`, a result whose `stage` is missing or another stage's is an error that says how to fix it. `record` also keeps the result as that stage's for HEAD, as `pipeline verify --stage` does, and prints the input back unchanged, so a wrapping override can end with `| conductor pipeline verify-result record --stage "$VERIFY_STAGE"`.

Exit status: 0 when the result fits, 1 when it doesn't (or can't be read), 2 on a usage error.

Usage: conductor pipeline verify-result [OPTIONS] <ACTION>

Arguments:
  <ACTION>
          check: validate only; record: validate, keep it for HEAD and print it back

          Possible values:
          - check:  Validate the result
          - record: Validate it, keep it as the stage's result for HEAD and print it back

Options:
      --stage <STAGE>
          The stage the result must be for (required by record)

          Possible values:
          - lint:   fmt and clippy, or the `lint` commands
          - build:  The build, test targets' compile, pending snapshots and validate
          - test:   Tests, the flaky rerun, `[[test_when]]`, smokes and script tests
          - device: The `device` commands and `stage = "device"` suites

      --step <NAME>
          The step name messages use (default: verify-<stage>, else verify)

      --repo <DIR>
          The repo or worktree root (default: the current directory)

  -h, --help
          Print help (see a summary with '-h')
```

## conductor pipeline changed

```text
Match changed paths against globs, or against the repo's declared reviewers, and print the result as one line of JSON (#3899).

Reads the changed paths, one per line, from `--paths`. With `--glob` it prints `{"matched", "files"}`: whether any path matched any glob, and which. With `--reviewers` it prints `{"reviewers": [{"agent", "marker", "matched", "files"}]}`, one entry per `[[review.reviewers]]` in .conductor/pipeline.toml, which detect-declared-reviewers.sh turns into markers.

The globs follow the `[[test_when]]` rule: `*` matches within one folder, `**` as a whole segment crosses folders, `?` is one character other than `/`, a trailing `/` means `/**`, and the rest is literal and case-sensitive. Reads no database and no conductor config.

Exit status: 0 whether or not anything matched, or 1 on an invalid pipeline.toml, an unreadable paths file or a blank or absolute glob, printed on stderr.

Usage: conductor pipeline changed [OPTIONS] --paths <FILE> <--glob <GLOB>|--reviewers>

Options:
      --paths <FILE>
          Read the changed paths, one per line, from FILE (`-`: stdin)

      --glob <GLOB>
          A glob on the repo-relative path (repeatable)

      --reviewers
          Match each `[[review.reviewers]]` entry instead of globs

      --repo <DIR>
          The directory whose .conductor/pipeline.toml `--reviewers` reads (default: the current directory)

      --format <FORMAT>
          Output format

          Possible values:
          - json: One line of JSON

          [default: json]

  -h, --help
          Print help (see a summary with '-h')
```

## conductor pipeline review-state

```text
Aggregate the review swarm's outputs and print the review-aggregator result as one line of JSON (#3707), as aggregate-reviews.sh's FLOW_OUTPUT.

Reads the engine's prior_contexts from `--input` (`-`: stdin), else from the PRIOR_CONTEXTS environment variable (or the file $PRIOR_CONTEXTS_FILE names, when it is set). The rules are conductor-core's `pipeline::review_state`. Reads no database and no conductor config. Reads files at git HEAD in the current directory, to check the line review-reply-check quotes for a finding it says is still open (#3866).

Exit status: 0, or 1 with the fail-closed aggregate (never an approval) when the prior contexts aren't a JSON array or hold no reviewer output; the reason goes to stderr.

Usage: conductor pipeline review-state [OPTIONS]

Options:
      --input <FILE>
          Read the prior_contexts JSON from FILE (`-`: stdin) instead of $PRIOR_CONTEXTS (or $PRIOR_CONTEXTS_FILE)

      --warnings-block <BOOL>
          Whether warning findings block (`[review] warnings_block`, which the script reads)

          [default: true]
          [possible values: true, false]

      --format <FORMAT>
          Output format

          Possible values:
          - json: One line of JSON, the step's FLOW_OUTPUT

          [default: json]

  -h, --help
          Print help (see a summary with '-h')
```

## conductor pipeline posted-reviews

```text
Read the conductor reviews of a PR from what `gh` returned, and print them as one line of JSON (#4125).

Stdin is the PR's reviews as the REST API returns them (`--delivery review`), or its issue comments as GraphQL nodes with `databaseId`, `isMinimized`, `createdAt`, `url`, `body`, `authorAssociation` and `author { login __typename }` (`--delivery comment`): JSON arrays, objects or both. Empty input is a PR without reviews. Calls no GitHub, and reads no database and no conductor config.

Prints `newest_id`, `standing_id` (the newest that isn't dismissed), `ignored_untrusted` (posts with the review marker by an author who isn't trusted) and `reviews`, newest first: `id`, `url`, `commit`, `state` (approved, changes_requested, commented, or dismissed, also for a folded comment), `author`, `posted_at` and `data`. `data.kind` is readable (with the verdict, scope and findings), missing, or unreadable (with a `message`).

A trusted author is an OWNER, MEMBER or COLLABORATOR, or a bot `--trusted-bots` names.

Exit status: 0 for any answer, 1 when the input can't be read (the reason on stderr), 2 for a wrong call.

Usage: conductor pipeline posted-reviews [OPTIONS] --delivery <DELIVERY>

Options:
      --delivery <DELIVERY>
          What stdin holds: the repo's `[review] delivery`

          Possible values:
          - review:  Formal PR reviews (REST)
          - comment: Issue comments with the review marker (GraphQL nodes)

      --trusted-bots <LOGINS>
          The logins of the bots whose reviews count, with their `[bot]` suffix, separated by commas

  -h, --help
          Print help (see a summary with '-h')
```

## conductor pipeline review-body

```text
Build what `submit-review` posts on a PR, and print it as one line of JSON (#4729).

Stdin is one JSON object: `aggregate` (review-aggregator's output), `delivery` (review or comment), `own_pr`, `base`, `reviewed_commit`, `pr_head`, `scope` (`kind`: full, or incremental with `since` and `paths`), `previous_round` (fetch-previous-round's output), `detected` (`code`, `security`, `workflow`: null when the detector failed; `context`), `sections` (`skipped_reviewers`, `coverage`, `since_last_review`), `pipeline_notice` (`text`, `withhold_approval`), `repo_sections`, `file_issues` and `filed` (`key`, `number` and `url` of each issue filed so far). A value that isn't known is null, not left out.

Prints `body`, `event` (approve, request_changes or comment), `overall_approved`, `comment_reasons` (pipeline_changed, stale, incomplete, needs_sign_off, own_pr, delivery), `issues` to file (`key`, `title`, `body`, `labels`), `dropped` findings (with `why`: outside_diff or already_blocking), `has_data`, the filtered `aggregate`, `incomplete` and `stale`. Call it again with `filed` to get the body that links the issues. Messages for the log go to stderr.

Reads the git history of the current directory. Calls no GitHub, and reads no database and no conductor config.

Exit status: 0 for any answer, 1 when the input can't be read (the reason on stderr), 2 for a wrong call.

Usage: conductor pipeline review-body

Options:
  -h, --help
          Print help (see a summary with '-h')
```

## conductor pipeline review-result

```text
Check what `submit-review` printed against pipeline/review-result.schema.json, for a repo's override of the script (#4729).

Reads the step's output from stdin: a FLOW_OUTPUT block, or its JSON. Prints nothing when it fits. Reads no database.

Exit status: 0 when it fits, 1 when it doesn't (one line on stderr names the script, the field, and what it expected and got), 2 for a wrong call.

Usage: conductor pipeline review-result

Options:
  -h, --help
          Print help (see a summary with '-h')
```

## conductor pipeline review-scope

```text
Decide what the next review of a PR covers, or that an earlier one can be reused, and print it as one line of JSON (#4125).

`full`, and `incremental` with a commit in `--since`, are taken as they are. `resolution`, the review after a base conflict was resolved, covers the PR's files that changed since `--since`. `auto`, and `incremental` without a usable commit, choose from `--reviews`: the commits since the last review, or the whole PR.

Prints `next` (`kind`: full; incremental, with `since` and `paths`; or reuse, with `review_id` and that review's `scope`) and `reason` (`code` and `text`). `paths` is null for no limit. The codes: requested, first_review, new_commits, history_rewritten, head_already_reviewed, forced, review_dismissed, no_review_data, tests_accepted, resolution and reviews_unreadable.

Reads the git history of the current directory. Calls no GitHub, and reads no database and no conductor config.

Exit status: 0 for any answer, 1 when a file or the git history can't be read (the reason on stderr), 2 for a wrong call.

Usage: conductor pipeline review-scope [OPTIONS] --requested <REQUESTED>

Options:
      --requested <REQUESTED>
          The scope the review is asked for with

          Possible values:
          - auto:        The commits since the last review
          - full:        The whole PR
          - incremental: The commits since `--since`
          - resolution:  The PR's files that changed since `--since`, after a base conflict was resolved

      --since <SHA>
          The commit an incremental or resolution review starts after

      --paths <JSON>
          The files an incremental review is limited to, as a JSON array (`[]`: no limit)

      --base <BRANCH>
          The PR's base branch, for a resolution review

      --reviews <FILE>
          The PR's reviews: the output of `pipeline posted-reviews`. Without it they count as unreadable

      --acceptance <FILE>
          Whether a person accepted the last review's findings: the output of `pipeline review-acceptance`

      --force
          Review the whole PR again when the last review covers HEAD

      --allow-reuse
          Allow the last review to be reused when it covers HEAD

  -h, --help
          Print help (see a summary with '-h')
```

## conductor pipeline pr-facts

```text
Collect the facts about the PR checked out here that decide whether it can merge, and print them as one line of JSON (#4730).

It decides nothing. `--input` holds what the caller read from GitHub: a JSON object with `pr`, `default_branch`, `reviews`, `checks`, `base_fetch` and `replies` (or null), each as `exit`, `stdout` and `stderr` of the command that read it; `delivery`, `trusted_bots`, `recipe_path` and `pipeline_file_pattern`; `ticket`, `run_id` and `signed_off_sha`, each of which can be null; and `request`, the step's nine true-or-false inputs.

Prints `pr`, `local_head`, `verify_recipe`, `verify_recipe_path`, `review`, `acceptance`, `acceptance_gap`, `sign_off`, `gate_sign_off`, `github_approval`, `answered_by`, `earlier_acceptances`, `ended_acceptances`, `checks`, `pipeline_files`, `base`, `request` and `unreadable`, as pipeline/pr-facts.schema.json describes them. A fact that can't be read is null and `unreadable` names it, with the reason. A null fact it doesn't name means that there is none. Fetch the base branch first.

Reads the git history of the current directory and, with a `run_id`, conductor's database, opened read-only. Calls no GitHub and changes nothing.

Exit status: 0 for any answer, 1 when the input can't be read (the reason on stderr), 2 for a wrong call.

Usage: conductor pipeline pr-facts --input <FILE>

Options:
      --input <FILE>
          What the caller read from GitHub, as JSON

  -h, --help
          Print help (see a summary with '-h')
```

## conductor pipeline pr-ready-check

```text
Hold the decision of the merge check's rules against the floor that no repo can change, and print the decision that counts as one line of JSON (#4126).

`ready` becomes `refuse` when the PR is closed or a draft, the local head isn't the PR's, no trusted review and no person's recorded answer covers the head, a required check failed, the PR changes the review pipeline and no person approved that or will be asked at the merge gate, or a fact these need couldn't be read. Any other decision passes unchanged. Rules that failed, printed nothing or printed anything but a decision, as pipeline/pr-ready-decision.schema.json describes it, refuse too.

Prints `decision` and `floor`, the points that changed it, each with a `code` and a `message`; `floor` is empty when nothing was changed. Reads the two files and no database, calls no GitHub and changes nothing.

Exit status: 0 for any answer, a refusal too, 1 when a file can't be read (the reason on stderr), 2 for a wrong call.

Usage: conductor pipeline pr-ready-check --facts <FILE> --decision <FILE> --rules <PATH> --rules-exit <N>

Options:
      --facts <FILE>
          The facts: the output of `pipeline pr-facts`

      --decision <FILE>
          What the rules printed

      --rules <PATH>
          The rules file that ran, which messages name with its layer: base when it is in $CONDUCTOR_PIPELINE_BASE/scripts, else repo

      --rules-exit <N>
          The exit status of the rules

  -h, --help
          Print help (see a summary with '-h')
```

## conductor pipeline hook-context

```text
Print the caller values a non-review hook receives as one line of JSON (#3707), as hook-context.sh's FLOW_OUTPUT.

Reads the engine's prior_contexts from `--input` (`-`: stdin), else from the PRIOR_CONTEXTS environment variable (or the file $PRIOR_CONTEXTS_FILE names, when it is set); anything but a JSON array counts as `[]`. The PR number, URL and head SHA are passed in (the script resolves them with gh and git). Reads no database and no conductor config.

Exit status: 0. When a value can't be read, every hook_* value is empty and the reason goes to stderr.

Usage: conductor pipeline hook-context [OPTIONS]

Options:
      --input <FILE>
          Read the prior_contexts JSON from FILE (`-`: stdin) instead of $PRIOR_CONTEXTS (or $PRIOR_CONTEXTS_FILE)

      --pr-number <N>
          The PR number ("" when unknown)

          [default: ""]

      --pr-url <URL>
          The PR URL ("" when unknown)

          [default: ""]

      --head-sha <SHA>
          The head commit SHA ("" when unknown)

          [default: ""]

      --format <FORMAT>
          Output format

          Possible values:
          - json: One line of JSON, the step's FLOW_OUTPUT

          [default: json]

  -h, --help
          Print help (see a summary with '-h')
```

## conductor pipeline commit-message

```text
Print the squash commit message for a PR (#3708), for verify-and-merge's squash-merge.sh.

Reads the PR as `gh pr view --json title,body,commits` prints it. The subject is `<title> (#N)`; the body is the PR's Summary (or first paragraph) without HTML comments or sentences naming a local path, a `Closes #N` line per linked issue, and the commits' Co-Authored-By and Claude-Session trailers, deduplicated. The rules are conductor-core's `pipeline::commit_message`. Reads no database and no conductor config.

Exit status: 0, or 1 when the PR JSON can't be read or the PR number isn't a number, printed on stderr.

Usage: conductor pipeline commit-message [OPTIONS] --pr-json <FILE>

Options:
      --pr-json <FILE>
          The PR JSON file (`-`: stdin)

      --pr-number <N>
          The PR number (default: $PR_NUMBER)

      --issues <NUMBERS>
          The linked issue numbers, separated by spaces (default: $LINKED_ISSUES; a `{{...}}` placeholder counts as none)

      --format <FORMAT>
          Output format

          Possible values:
          - json: One line of JSON: `{"subject": …, "body": …}`
          - text: `Subject: …`, `Body:` and the body, as squash-merge.sh's dry run prints it

          [default: json]

  -h, --help
          Print help (see a summary with '-h')
```

## conductor pipeline pr-body

```text
Print the PR description built from the engine's prior_contexts (#3708), for pr-body.sh, or splice a `## Smokes` or `## Verification` section into an existing PR body.

Reads the prior_contexts from `--input` (`-`: stdin), else from the PRIOR_CONTEXTS environment variable (or the file $PRIOR_CONTEXTS_FILE names, when it is set), and the plan gate's answer from PLAN_GATE_FEEDBACK (unset, or the literal `{{human_review.feedback}}`, means the gate never ran). The section defaults to PR_BODY_SECTION. The rules are conductor-core's `pipeline::pr_body`. Reads no database and no conductor config.

With `--replace-in FILE` (only with `--section smokes`, `verification` or `removed-tests`), prints that PR body with its `## Smokes` section replaced (or inserted before `## Risks and open questions`, else before a trailing Closes line, else at the end), as update-pr-smokes.sh does after a push. The section is `--section-file`'s text when given, else built from the prior contexts; without one the body is printed unchanged. `--section removed-tests` (#3986) splices the `## Removed or changed tests` section the same way, from `--section-file` only, and an empty file removes the section. `--section verification` (#4022) splices the `## Verification` section, inserted before `## Smokes`, else before `## Removed or changed tests`, else where Smokes would go; an empty section leaves the body unchanged.

When verify recorded the commit it tested, `## Verification` names it and carries `<!-- conductor:verified-sha <sha> -->` and `<!-- conductor:verified-passed [names] -->`. `--head` (default: PR_BODY_HEAD) is the commit the body is written for; when it differs from the tested one, the section says the later commits were not verified.

Exit status: 0 (with no output when there is nothing to write), or 1: with nothing on stderr when the prior contexts are empty or a bare `{{...}}` template, with the reason on stderr when they can't be read.

Usage: conductor pipeline pr-body [OPTIONS]

Options:
      --input <FILE>
          Read the prior_contexts JSON from FILE (`-`: stdin) instead of $PRIOR_CONTEXTS (or $PRIOR_CONTEXTS_FILE)

      --section <SECTION>
          The text to print (default: $PR_BODY_SECTION, else the whole body)

          Possible values:
          - full:          The whole description
          - smokes:        Only the `## Smokes` section
          - decisions:     Only the Decisions text, without its heading
          - verification:  Only the `## Verification` section, with the commit verify tested
          - removed-tests: The `## Removed or changed tests` section; only with `--replace-in` and `--section-file`

      --replace-in <FILE>
          The PR body file to put the section in

      --section-file <FILE>
          The rendered section to put in `--replace-in`'s body

      --head <SHA>
          The commit the body is written for; `## Verification` flags it when it isn't the one verify tested (default: $PR_BODY_HEAD; empty: none)

  -h, --help
          Print help (see a summary with '-h')
```

## conductor pipeline removed-tests

```text
List the tests a PR removes, renames, moves or flips (#3986), for review-pr's detect-removed-tests step.

Compares the test names in each changed file between the merge base of `--base` and `--head` and `--head` itself (the whole PR diff, renamed files by their old path). Test declarations are recognised for Rust (`#[test]`, `#[tokio::test]`, `#[rstest]`, … and `fn test_*` under `tests/`), Swift (`func test…`, `@Test`) and JS/TS (`it(`, `test(`), plus the `[[test_pattern]]` entries of `--patterns-from`'s .conductor/verify.toml (the base branch, never the PR's own). Within a file, a gone test and a new one with similar names pair as a rename, which is flipped when the names suggest the opposite expectation (`accepts`/`rejects`, `re_runs`/`refuses`, a negation on one side, …). A test that left one file for another is moved. The rules are conductor-core's `pipeline::removed_tests`. Reads no database and no conductor config.

`--format json` prints `{removed, flipped, renamed, moved, config_error, section}`; `--format section` prints only the PR body's `## Removed or changed tests` section (nothing when no test is listed). An invalid verify.toml at `--patterns-from` is reported in `config_error`, and the built-in patterns still run.

Exit status: 0, or 1 when git can't find the merge base or list the changes, printed on stderr.

Usage: conductor pipeline removed-tests [OPTIONS] --base <REF>

Options:
      --base <REF>
          The base: the PR's base branch, such as origin/main

      --head <REF>
          The PR's head

          [default: HEAD]

      --patterns-from <REF>
          Read `[[test_pattern]]` from this ref's .conductor/verify.toml (default: none)

      --repo <DIR>
          The repo or worktree root (default: the current directory)

      --format <FORMAT>
          Output format

          Possible values:
          - json:    The lists, the config error and the PR body section, as JSON
          - section: Only the PR body's `## Removed or changed tests` section

          [default: json]

  -h, --help
          Print help (see a summary with '-h')
```

## conductor pipeline review-acceptance

```text
Say whether a person accepted a review's blocking findings at iterate-pr's review stop (#3853) or pushback gate (#3865), or at prepare-merge's merge gate (#4301), as one line of JSON.

The answer comes from the gate's own row in conductor's database, never from a review, a comment or an agent's output. "Review stop" below and in `reason` means any of these gates. `--gate-run` reads the newest review stop of one iterate-pr run, for record-review-acceptance.sh. `--for-run` with `--pr` and `--head` finds the newest one about that PR and commit in the calling run's repo, for check-pr-ready.sh; only it reads the merge gate, and only one that asked about removed or flipped tests. `--withheld-review` with `--for-run` and `--pr` reads the newest answer at the merge gate of an earlier prepare-merge run about that PR, in the calling run's repo, whose gate asked a person to sign off the withheld review of a PR that changes the review pipeline (#4649); a gate that asked only about something else is skipped. It takes no `--head`: check-pr-ready.sh decides whether the answer's commit covers the PR's head. The rules are conductor-core's `workflow::review_acceptance`. Opens the database read-only and never migrates it.

Prints `accepted` and `reason` (why not, "" when accepted), and for an acceptance also `run_id`, `gate_step_id`, `pr_number`, `head_sha`, `review_id`, `accepted_by`, `accepted_at`, `note`, `findings`, `sign_offs` (those of the findings about a removed or flipped test), `via` (`review_stop`, `pushback` or `merge_gate`) and `recorded` (posted on the PR). With `--withheld-review` an approval has `run_id`, `gate_step_id`, `pr_number`, `head_sha` (the commit the gate asked about), `accepted_by`, `accepted_at`, `note` and `via` (`merge_gate`), and none of the fields about findings.

Exit status: 0 for either answer, 1 on an error, which includes an answer about a withheld review that can't be read (such as a gate row without its commit).

Usage: conductor pipeline review-acceptance [OPTIONS]

Options:
      --gate-run <RUN_ID>
          The iterate-pr run whose review stop to read

      --for-run <RUN_ID>
          The run that asks; its repo is searched for the review stop

      --pr <N>
          The PR number

      --head <SHA>
          The reviewed commit, the full SHA

      --withheld-review
          Read the answer about the PR's withheld review at an earlier prepare-merge run's merge gate, not an acceptance of findings

  -h, --help
          Print help (see a summary with '-h')
```

## conductor pipeline accepted-tests

```text
Say which of a PR's removed or flipped tests a person accepted (#4312), as one line of JSON.

A person accepts such a test at one of iterate-pr's review gates, at prepare-merge's merge gate (#4381), or with a reply on the PR that answers the finding and names the test file. The acceptance holds for the rest of the PR while the test stays removed or flipped: git history is checked, so a test that was restored, or whose kind or new name changed, is asked about again. The records come from the script steps' own rows in conductor's database, never from a comment. The rules are conductor-core's `pipeline::accepted_tests` and `workflow::review_acceptance`. Opens the database read-only and never migrates it.

`--gate-run` prints what the approved gate of one iterate-pr or prepare-merge run accepts, for record-review-acceptance.sh and record-gate-answer.sh, with the state at the commit it was about. `--for-run` with `--pr` prints the state at `--head`, for detect-removed-tests.sh and accepted-tests.sh, and adds this round's replies from $PRIOR_CONTEXTS (or the file $PRIOR_CONTEXTS_FILE names) when it is set.

Prints `head`, `accepted_tests` (`file`, `name`, `kind`, `new_name`, `count`, `accepted_by`, `accepted_at`, `via`, `commit`, `url`, `lines`), `open_tests` (the listed tests that still need a decision), `new_acceptances` (what the gate or this round's replies accept, for the step to record), `section` (the PR body's `## Removed or changed tests`) and `warnings` (why an acceptance could not be checked).

`--for-run` also prints `accepted_findings` (#4520): the other findings a person accepted on the PR, at any of those gates, that still hold at `--head`, because the finding's file and every file its text names are the same as at the accepted commit. Each has `reviewer`, `file`, `line`, `severity`, `message`, `accepted_by`, `accepted_at`, `commit` and `via`.

Exit status: 0, or 1 on an error, printed on stderr.

Usage: conductor pipeline accepted-tests [OPTIONS] --base <REF>

Options:
      --gate-run <RUN_ID>
          The iterate-pr or prepare-merge run whose gate was approved

      --for-run <RUN_ID>
          The run that asks; its repo is searched for acceptances

      --pr <N>
          The PR number

      --head <REF>
          The PR's head (default: HEAD)

      --base <REF>
          The base: the PR's base branch, such as origin/main

      --patterns-from <REF>
          Read `[[test_pattern]]` from this ref's .conductor/verify.toml (default: none)

      --repo <DIR>
          The repo or worktree root (default: the current directory)

  -h, --help
          Print help (see a summary with '-h')
```

## conductor pipeline schema-versions

```text
Print the database schema versions this conductor supports, one per line (#4110), for lib-branch-home.sh.

Each line is `<name>`, `<table>` and `<version>`, separated by tabs: conductor's own schema first, then each runkon store that keeps tables in conductor's database. The table is the one that holds the version there. Opening a database migrates every schema that is older in it, and is refused when one is newer, so the pipeline compares these versions with the real database before it runs a branch's build.

Reads no database and no config, and creates nothing.

Usage: conductor pipeline schema-versions

Options:
  -h, --help
          Print help (see a summary with '-h')
```

## conductor pipeline schema

```text
Print the JSON Schema of a settings file, as this conductor reads it (#4425).

`pipeline` is .conductor/pipeline.toml, `verify` .conductor/verify.toml and `config` ~/.conductor/config.toml. An editor that reads a `#:schema` first line (Taplo and the extensions built on it) completes and checks the file with it. The same schemas are committed in conductor-ai's docs/schemas/.

Reads no settings file, no database and no config, so it never prints a value from one.

Usage: conductor pipeline schema <FILE>

Arguments:
  <FILE>
          The settings file

          Possible values:
          - pipeline: .conductor/pipeline.toml
          - verify:   .conductor/verify.toml
          - config:   ~/.conductor/config.toml

Options:
  -h, --help
          Print help (see a summary with '-h')
```
