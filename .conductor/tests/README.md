# Pipeline script tests

Fixture tests for the decision logic in `.conductor/scripts/`: `aggregate-reviews.sh` (since #3707 the wrapper around
`conductor pipeline review-state`, whose rules are conductor-core's `pipeline::review_state` unit tests),
`show-plan-decisions.sh`, the `detect-*.sh` scripts with `lib-diff-range.sh` (`detect-engine-doc-changes.sh`, which only conductor-ai's `hook-reviewers` workflow runs, is in `test-detect-conductor-scripts.sh`, which the pipeline base leaves out; conductor-ai's DB Migrations reviewer is declared in `[[review.reviewers]]`; `detect-declared-reviewers.sh`, the markers of the reviewers declared in `[[review.reviewers]]`, is in `test-detect-declared-reviewers.sh`, #3899), `fmt-fix.sh`,
`submit-review.sh`, `reuse-review.sh`, `review-scope.sh` and `fetch-previous-round.sh` (who counts as a trusted reviewer), `disputed-reviewers.sh` and `select-reviewers.sh` with `lib-reviewers.sh` (the disputed-only re-review: which reviewers are disputed, the carry check on HEAD, the selection and hook mode, `test-disputed-reviewers.sh` and `test-select-reviewers.sh`; `test-aggregate-reviews.sh` and `test-submit-review.sh` cover the carried reviewers, #3720), `review-stop.sh` and `needs-triage.sh` (iterate-pr's review stop: a finding that repeats after triage, the `max_review_rounds` cap, and whether the gate's answer runs triage: approved accepts the findings, rejected, recorded by `stop-gate-rejected.sh`, runs another round with its feedback, `test-review-stop.sh` and `test-needs-triage.sh`, #3721, #3724; that feedback next to the previous findings in the next round, `test-fetch-previous-round.sh`, and from the rejected gate through both workflows, with the reviewer's `resolved`, `open` or missing ruling in the aggregate, `test-previous-round-carryover.sh`, #4689), `record-review-acceptance.sh` (the comment that shows an acceptance, posted once, `test-record-review-acceptance.sh`; a stub conductor answers `pipeline review-acceptance` there and in `test-verify-and-merge-ready-gate.sh`, whose forged-acceptance case uses the real one, #3853), `pushback-disputed.sh` (what the gate after a pushback re-review shows and records for an acceptance, with unreadable contexts, a failing gh and forged comments, `test-pushback-disputed.sh`; `test-verify-and-merge-ready-gate.sh` feeds its record to `check-pr-ready.sh`, #3865), `triage-coverage.sh` with `lib-findings.sh` (the finding match it shares with `review-stop.sh`: triage must classify every blocking finding of the round, including those the gate feedback doesn't name, a retry for the missing ones and a failure when the retry still misses, `test-triage-coverage.sh`, #3737), `review-scope.sh` in review-pr mode (explicit scopes pass through without gh, `auto` chooses from the last review without reuse, an unknown scope fails, `test-review-scope.sh`, #3627; the `resolution` scope after a base conflict: only the PR's files changed since the last review, so a second, unchanged PR file and a base-only file aren't reopened, its fallbacks to a full review and `review_paths` on reuse, with `lib-diff-range.sh`'s `SCOPE_PATHS` in `test-detect-scripts.sh`, #4211), `check-pr-ready.sh`, `wait-for-pr-checks.sh`, `post-verification.sh`, `check-summary.sh`, `update-pr-summary.sh`, `merge-gate.sh`, `record-gate-answer.sh`, `sync-base.sh` and `push-base-merge.sh` (with `lib-base-merge.sh`: which commits since the answer are clean merges of the base, #3855; removed or flipped tests asked about at the gate, from `check-pr-ready.sh`'s `sign_off_findings` to the recorded approval, #4301; a conflict at the start: `check-pr-ready.sh`'s `base_conflicts`, `push-base-merge.sh`'s `CONFLICT_FILES` and `RESTORE_ON_REFUSE`, and the env of verify-and-merge's block for it, #3869; a resolution compared with git's own merge: lines lost outside the conflicts git reported refused above 20 in one file or for a file deleted outside a conflict, a modify/delete deletion kept, smaller changes listed in `outside_conflicts`, and marker lines kept as data, #4407), `acceptance-fix.sh` (the one fix after a failed verification: a declined or unsafe fix resets the checkout and pushes nothing, a good one is pushed with a comment giving each changed test's reason; with `post-verification.sh`'s `AUTO_FIX` and `AFTER_FIX` and the block and child workflows for it, #3876), a recipe's refusal in `post-verification.sh` (the Refused report, posted once, and the `FLOW_STOP: refused: ` stop with no fix, also after a fix and in a dry run; a refusal with `verified: true`, a blank reason or no object fails without a marker, #4077) and `squash-merge.sh` (verify-and-merge; `lib-criteria.sh` decides which criteria need a person, whether the gate opens and what its prompt says, and the answer recorded on the PR, #3778), the two parts of verify-and-merge (#4216): `record-prepared.sh` and `read-prepared.sh` (the `## Prepared for merge` record on the PR, written once per prepare and read back, a moved head or dirty tree refused, no record read as `not_prepared`), `sync-base.sh`'s `PREPARE_AGAIN` mode (a conflict, a hand-edited merge or new commits end with `prepare_again` and push nothing), `wait-for-pr-checks.sh`'s `ON_FAIL=report` and its progress line at every poll (the counts, the names that still run, one line per poll and `FLOW_STOP:` still last, #4329), `prepared-outcome.sh` (an unchanged base merges, any failure after the base moved is `failed_after_base`), `post-prepared.sh`, `stop-prepare-again.sh`, a PR that starts to conflict during the preparation (#4628: `wait-for-pr-checks.sh`'s `ON_CONFLICT` after two `CONFLICTING` reads with a required check not registered, `read-prepared.sh`'s `conflict`, `conflict-ends-prepare.sh`, and a structural check that nothing in `prepare-merge` runs after a wait's `base_conflict`), the base branch's required contexts read from its rules by `lib-pr-checks.sh` (a context not registered on the head is pending in `wait-for-pr-checks.sh` and `squash-merge.sh`, a failed read falls back with one warning) and the retry after a refused merge (`squash-merge.sh`'s `ON_REFUSED=report`, `prepared-outcome.sh`'s `checks_failed`, the scripts in merge-prepared's order, #4269), and structural checks that merge-prepared runs verify only after a moved base, never verify-acceptance, and that every person gate verify-and-merge reaches is in prepare-merge's calls and none in merge-prepared's (in `test-verify-and-merge-prepared.sh`, whose structural checks of the blocks before the gate read prepare-merge since then), `ci-check-result.sh` (a CI check's result for one commit, telling a passed step from a path-filtered job that reported success without running it, `test-ci-check-result.sh`, #3684), `wait-criterion-checks.sh` (the wait after verify-acceptance for the GitHub check a `needs_check` criterion names: a pass, a failure, a check still running at the limit, one not on the head or skipped, a head that moved during the wait, no `needs_check`, a dry run, `[acceptance] max_check_wait` read from the base branch, and `merge-gate.sh` reading the rewritten report, `test-wait-criterion-checks.sh`; `post-verification.sh` reading it from `prior_contexts` in `test-verify-and-merge-post-verification.sh`, #4521), `pr-body.sh` (the PR description builder; since #3708 the wrapper around `conductor pipeline pr-body`, whose rules are conductor-core's `pipeline::pr_body` unit tests, as are those of `squash-merge.sh`'s commit message, `pipeline::commit_message`, and `update-pr-smokes.sh`'s `## Smokes` splice; the `## Verification` refresh with the commit verify tested, one PR edit for both sections and an old conductor are in `test-smoke-workflows.sh`, #4022), `verified-sha.sh` (the recorded commit read from inside `## Verification` only: a match, a mismatch after a later push or a base merge, no record, `--check` passed or only skipped, the `--pr` path and usage errors, `test-verified-sha.sh`, #4022), `verify.sh` (its `tested_sha`, HEAD on a clean tree and none when tracked files are dirty or HEAD moved, #4022; which checks run, its failure signature, and the reruns of changed tests, #3485; `[[test_when]]` suites run through `lib-test-when.sh`, which names the failing tests, #3980, and says which timed out or were ended by a signal, #4131), `merged-suites.sh` (the `[[test_when]]` suites verify-and-merge runs after the gate's base merge or a resolved conflict: matched on the PR's diff or the changes since the head before the merge, report and stop modes, the engine's variables a suite still sees, #4403, `test-merged-suites.sh`, with `post-verification.sh`'s `SUITE_REPORT`, `check-pr-ready.sh`'s `merged_from`, `sync-base.sh`'s `synced_from` and the workflow wiring in the `test-verify-and-merge-*.sh` files, #3980), `acceptance-checks.sh` (the checks before the acceptance criteria: what verify or CI passed on this head is skipped, everything else runs, the wait for CI, the device part and the report, with a stub gh and cargo and the real conductor, `test-acceptance-checks.sh`, with `ci-check-result.sh --report` in `test-ci-check-result.sh` and the workflow wiring in `test-verify-and-merge-prepared.sh`, #4364; the states of the tests a PR lists as proof, Rust ones by CI's list and by `cargo nextest list`, #4365; the record of a verify at approval that passed with nothing to push, `update-pr-smokes.sh` with `ONLY_PR_HEAD`, written only for exactly the PR's head on a clean tree, and acceptance-checks skipping its checks in both parts, `test-verify-at-approval-record.sh`, #4412; the wait for CI and the checks as two steps, `SPLIT=wait` and `SPLIT=run`: every check covered ends in the wait step with the same report, CI late, missing or failed, a check CI doesn't cover run once in the checks step, an early end, a checks step without usable evidence, and a Rust proof test that hands over, #4400; the same cases for ci-at-approval's and merge-prepared's split steps, read from their workflows, with `approval-outcome.sh` in `test-ci-at-approval.sh` and `prepared-outcome.sh` in `test-verify-and-merge-prepared.sh` naming a failure the same way from either step, #4617), `check-proof.sh` (that list compared with the issue's checklist: a missing or reworded criterion, a test that doesn't exist, didn't run or failed, no list, a fork, an older conductor, `test-check-proof.sh`; `lib-criteria-proof.sh`, which writes the list into the PR body and reads it back, is covered in `test-pr-body.sh`, `test-push-and-pr.sh` and `test-smoke-workflows.sh`, #4365), `check-measurements.sh` with `lib-measurements.sh` (the measurements a criterion asks for in the PR: a missing one named for take-measurements' one more try, all taken, an empty list, a plan without the field, an unreadable history and the workflow and brief wiring, `test-check-measurements.sh`; the `## Measurements` section filled in, the line for one still missing and no section for an empty list in `test-push-and-pr.sh`, its splice and the latest list in `test-pr-body.sh`, #4522), `needs-person.sh` with `lib-needs-person.sh` (what an agent says needs a person: the entries no trusted approval covers, an approval that holds after a new commit, a new entry asked about, an untrusted approval, a later round merged into the body by `update-pr-smokes.sh`, and text that tries to break out of the description or the prompt, `test-needs-person.sh`; the `## Needs a person` section in `test-pr-body.sh`, and `merge-gate.sh`'s prompt and `record-gate-answer.sh`'s record in `test-verify-and-merge-merge-gate.sh`, #4785) and `verify-progress.sh` (whether the first fix-verify shrank the failures, #3486; kept for runs started before 0.39.0), `verify-next.sh` (verify.wf's stage loop: after a failed round, the lint agent, fix-verify or a stop, with the fix limits, the same-stage rule and the design's three cases, `test-verify-next.sh`, #4115; the loop's real runs are conductor-core's `workflow::tests::staged_verify`), `lint-fix-progress.sh` (lint-fix stops at the first fix round that leaves the worktree unchanged, `test-lint-fix-progress.sh`, #3667), `fail-verify.sh` (the resume rule its stop message gives, `test-fail-verify.sh`, #4128), `lib-setting-names.sh` (the reader of a renamed setting's old or new name, which `lib-pr-checks.sh` reads `[ci] runs_on_prs` with: one name, the other, neither or both, `test-lib-setting-names.sh`, #4605), `lib-verify-config.sh` (`vc_load`, which evals `conductor pipeline verify-config --format sh`, the parser command it picks, the old-conductor and parser errors, and crate resolution, `test-verify-config.sh`, #3569, #3705; the parser's own cases are conductor-core's `pipeline::verify_config` unit tests; `test-analyze-lint.sh`, `test-validate-workflows.sh` and the new cases in the verify, smoke and detect tests cover how each script reads it), `schema-diagram.sh` (regenerate the schema diagram when a migration changed, #3516), `merge-and-close.sh`, `check-mergeability.sh`, `sync-with-base.sh` and `comment-ticket-assessment.sh` (failed gh/git calls must fail the step, #3537), `push-and-pr.sh` (the PR title from the oldest commit with a built or `--fill` body, the ticket link, an existing PR, #3586), `hook-context.sh` (the caller values a non-review hook receives, `test-hook-context.sh`, #3620; since #3707 the
wrapper cases only, the values themselves are conductor-core's `pipeline::hook_context` unit tests), `review-notice.sh` with `lib-review-notice.sh` (review-pr's `pipeline-notice` step: the self-review notice, the pin-change section and the withhold flag, and a stub `submit-review.sh` override fed through `review-pr.wf`'s env wiring that must include the notice and not approve, and a `verify.toml` that counts only when its `[review]` table changed or can't be compared, `test-review-notice.sh`, #3641, #4082; that the review-pipeline list covers every file review-pr, its hooks and the listed scripts use, `test-review-pipeline-files.sh`, #4082; `test-submit-review.sh` covers the given values winning and the fallback), `lib-review-sections.sh` (the review body sections: the partial and Incomplete heading, the scope line, the in-PR off-diff split and the since-last-review outcomes, `test-review-sections.sh`, with a finding its reviewer ruled resolved, #4689; `test-submit-review.sh` covers them in the posted body with the `[review]` settings and the `review-body-sections.sh` hook, #3665, and the conductor markers forged in agent text: defused in the posted body, and losing to the real data marker in `test-review-delivery.sh` and each reader's tests, #3787), `push.sh` and `push-rebased.sh` with `lib-push-guard.sh` (the base-branch, detached-HEAD and expected-branch guard and the explicit `--force-with-lease=<branch>:<sha>`, `test-push.sh`, #3630), `unpushed-commits.sh` (iterate-pr's push after the post-rebase lint-fix: nothing ahead, a local commit ahead, no tracking ref and a detached HEAD, `test-unpushed-commits.sh`; `test-submit-review.sh` covers a reviewed commit that was never pushed, #4170), `device-pending.sh` (is the device stage still to run after review rounds deferred it: a deferred result, a pass, a skip, nothing to run, an override's failure, an unreadable result, whose quoted reason is never a progress line (#4329), and a dry run, then the real runner end to end, `test-device-pending.sh`; `VERIFY_DEFER` in `test-verify-stages.sh`, #4117), `device-on-base.sh` (may the merge leave the device suites to the base branch: a yes, a no, the proof files from the PR body, a dry run, a fork, an older conductor and an unreadable answer with a stub, the workflows' conditions, then the real `conductor pipeline device-on-base` and `pipeline verify --device-on-base` over a registered checkout, a base worktree and a PR worktree: clean base merges, a review fix and a conflict resolved by hand in a covered path, a proof test in a covered file, no or a mismatched `[queue.branch_suites]`, and an early check alone, `test-device-on-base.sh`, #4492), `rereview-outcome.sh` (resolve-base-conflict's last step: the re-review's blocking verdict passed up as `rereview_blocking` for a copy of prepare-merge older than 1.18.0, with no review, unreadable contexts and the workflows' wiring, `test-rereview-outcome.sh`, #4211), `fix-round.sh` (does prepare-merge's one `iterate-pr` call run after the review of a changed head: each marker of `check-pr-ready`, findings the merge gate asks about, accepted ones, a PR that can't be read and a large history, `test-fix-round.sh`, #4655), `continue-fix.sh` (a retry continues a fix a merge run committed and didn't push: no input, the recorded fix on top of the PR head, a commit the fix didn't make, a diverged branch, uncommitted changes and a checkout back on the PR head, each refusal naming the commits without a reset, `test-continue-fix.sh`; acceptance-fix.sh's record of the fix in `test-verify-and-merge-post-verification.sh`, #4766), `lib-check-text.sh` (the check before a script posts to GitHub: a refused issue and a refused PR comment post nothing, an older or missing conductor posts with a warning and any other error refuses, `test-check-text.sh`; every brief that posts names `conductor github check-text`, `test-agent-briefs.sh`, #4176), `lib-dirty-tree.sh` (the file list a refusal for uncommitted changes appends, with an untracked `<tracked file>-E`, `-e` or `.bak` marked as a likely `sed -i` backup, `test-lib-dirty-tree.sh`; the refusals of merged-suites, sync-base, push-base-merge, acceptance-fix, post-verification (an error) and the release checks name the files in `test-merged-suites.sh`, the `test-verify-and-merge-*.sh` files and `test-release.sh`, #4142), `lib-version.sh` (which versions a release branch may carry, `X.Y`, `X.Y.Z` and `X.Y.Z-<pre>` with no build metadata, and their SemVer order, `0.24.0-alpha` < `0.24.0` < `0.24.1-alpha`, `test-lib-version.sh`; check-release-ready's pre-release cases and the suffix kept in the notes and the PR title are in `test-release.sh`, and `scripts/release/bump.sh`'s `min_conductor` comparison in `test-release-bump.sh`, #4294), the `sed -i` and clean-worktree rules in every `can_commit: true` agent brief (`test-agent-briefs.sh`, #4142); the same file checks that resolve-base-merge's brief carries the migration-version rule (the base keeps its version, this branch renumbers to the next free one everywhere it is named, any versioned schema, #4143), that every section the ready check cites, *Timing and load* included, is a heading in the ticket guide, that the ready check holds both a time criterion needing an idle machine with no fallback and a load criterion stated as extra processes, and that verify-acceptance's *Load on the machine* rule reads the load and core count, caps added load at 2× the cores one process at a time, stops what it started and reports `needs_person` above the cap, #4230), the `release` workflow's scripts with `lib-release-config.sh` (the `[release]` settings, every readiness refusal, the push leased on the tested tip, the PR opened once and reused, the gate prompt, the approved-head checks around the merge, the rejection and the steps left by hand, plus fixtures under `fixtures/release/` showing that two downstream iOS repos' release processes fit the hooks and settings, `test-release.sh`; `delete-release-branch.sh`, the release branch deleted after the merge on a scratch bare origin or kept with a reason and a manual step, `test-delete-release-branch.sh`, #4783; conductor-ai's own release hook scripts, `release-version-checks.sh` with a stub `cargo` included (#4322) and a stub installed `conductor` that refuses or reads the release commit's settings (#4697), are in `test-release-conductor-hooks.sh`, and `release-ci-checks.sh` (what CI ran on the release commit, what runs here, each stop, the PR's list, `local_suite`, #4368) in `test-release-ci-checks.sh`; the pipeline base leaves both out, #3842), plus
`scripts/release/bump.sh` (the release commit), `scripts/release/upgrade-remote.sh` (upgrading another machine over SSH through a fake `ssh`: each failing step, never signalling the runner, the smoke counts, `--dry-run` and `--all`, the runner stopped before the install and started again after a failed one, `test-release-upgrade-remote.sh`, #4027, #4091), `scripts/release/package-base.sh` (the pipeline base tarball, #3542; `test-pipeline-base.sh` also packages the real repo and checks that every base workflow's script, agent, child workflow, snippet and schema references resolve inside the base except optional calls, and that no test kept in the base exercises a path listed in `pipeline/base.toml`'s `exclude` through `$SCRIPTS/`, `$TESTS_DIR/`, `$REPO_ROOT/.conductor/` or `lib_path`, with a line marked `base-exclude-ok` (a reference guarded by an existence check) skipped; with `PIPELINE_BASE_FULL=1` it also runs the extracted base's own `run.sh`, so the base must pass its tests standalone, and otherwise prints a `SKIP` line for that case, #4234; `PIPELINE_BASE_PART=I/N` reaches that nested run as `--part I/N`, and without it the nested run is whole, #4772), `scripts/prune-cargo-target.sh` (which debug/ build units of the shared cargo target dir it deletes by age, dry-run, the age setting and the skip while a build holds `debug/.cargo-lock`, `test-prune-cargo-target.sh`, #3685), `scripts/check-private-names.sh` (the private-name check: a planted name or ticket key in a tracked file's contents or path fails, redacted, and passes once removed; untracked files don't count; it skips without a list, `test-private-names.sh`, #4195, which the pipeline base leaves out), `scripts/check-test-leftovers.sh --scan` (the count of `-wal` and `-shm` files the tests left in a folder: none passes, some fail with the count, size and first 20 paths, and a missing folder or wrong usage exits 2, `test-check-test-leftovers.sh`, #4357, which the pipeline base leaves out), `scripts/check-script-size.sh` (the 200-line limit of a bash script in `.conductor/scripts/` on made-up folders: blank and comment lines don't count, a listed script's limit, a listed script at 200 or less or gone, and the real repo in under 5 seconds, `test-script-size.sh`, #4426, which the pipeline base leaves out), conductor-ai's rule for actions (`developer-context.md` and `repo-context.md` name its section in `docs/interfaces.md`, and the section has that name: the real repo, then copies with one of the three broken, `test-action-rule.sh`, #4736, which the pipeline base leaves out), `.config/nextest.toml` (the test time limit: the real nextest on a scratch crate with a 1-second period stops a sleeping test and runs the others, skipped without `cargo nextest`, `test-nextest-limit.sh`, #4131), verify-acceptance's warm probe (a real cargo fixture and the real `probe-copy.sh`: a probe worktree with `[acceptance] probe_copy`'s `target` cloned in, with its modification times, compiles only the edited crate where a cold build compiles them all; with `cp` stand-ins first on `PATH`, a `cp` that refuses the clone option copies nothing, prints the not-copied line and leaves a cold build, and a clone that fails partway leaves nothing of the path in the probe; skipped without cargo, `test-probe-copy.sh`, #4194, #4563), run.sh's `--part I/N` (every file in exactly one part for 1/1, 1/2 and 2/2, and 1/3 to 3/3, the `SLOW_FIRST` files spread over the parts, the same parts at `-j 1` and `-j 3`, named files split, an empty part, a run without `--part` and the wrong values, `test-run-part.sh`, #4772), `lib-path.sh` (`lib_path` lookup order and a repo override with no library copies, `test-lib-path.sh`, #3571), `lib-gh-retry.sh` (the 2 5 10 s retries of a transient gh error, the longer 2 to 30 s schedule of a GitHub 5xx and its fallback to `GH_RETRY_DELAYS`, no retry for a 404 or 422, and the `gh-retry: gave up on a transient error` line on stderr, `test-lib-gh-retry.sh`; `test-verify-and-merge-wait.sh` covers the line reaching wait-for-pr-checks.sh's stderr, #4265), run.sh's `--case TEXT` (one match, several matches in two files, a file without a match silent, no match, a failing case and its hint, `--part`, plain-text matching, the definitions and loops of skipped cases, and the library rule, `test-run-case.sh`, #4784), the guards around a test file that can't load `lib.sh` (a copied test file without `lib.sh` stops and changes nothing in the repo it is started in, git refuses https and ssh, an empty path in `commit_file`, `new_case` and `need_path`, and a `--case` case after a skipped `cd`, `test-lib-load.sh`, #4784), `lib.sh`'s own `die` (stderr only, and a stop of the whole test file from a `$(…)` subshell, `test-lib.sh`, #3702) and `lib-branch-home.sh` (when a branch build may open the real conductor database, #3469).
`quick-check.sh` (`test-quick-check.sh`) and `approval-mode.sh`, `after-base-mode.sh` and `approval-outcome.sh`
(`test-ci-at-approval.sh`), the scripts behind `checks_after_review = "quick"` (#4367). `ci-status.sh`, `fix-ci`'s wait for
CI and the failed checks it gives the fix agent (`test-ci-status.sh`; the workflow's real runs are conductor-core's
`workflow::tests::fix_ci`), and that no agent file has a push step (`test-agent-briefs.sh`, #4786).
Plain bash (3.2 compatible), plus `jq`, `git`, `cargo`, `rustfmt` and `sqlite3`. CI runs them in two parts, the
**Pipeline Scripts (1/2)** and **(2/2)** jobs with `run.sh --part N/2`, decided by the **Pipeline Scripts** job, when `.config/**`, `.conductor/scripts/**`, `.conductor/tests/**`, `scripts/release/**`, `scripts/prune-cargo-target.sh`, `scripts/check-private-names.sh`, `scripts/check-test-leftovers.sh`, `scripts/check-script-size.sh`, `scripts/script-size-limits.txt`, `scripts/passed-tests.py` or the
`pipeline verify-config` sources change. The nested standalone run of the packaged base's tests in
`test-pipeline-base.sh` needs `PIPELINE_BASE_FULL=1`; the **Pipeline Base (1/2)** and **(2/2)** jobs, the release
suite step (`local_suite`) and `release-ci-checks.sh` set it. With `PIPELINE_BASE_PART=I/N` as well, the nested run is
`run.sh --part I/N`: the two Pipeline Base parts set `1/2` and `2/2`, and the **Pipeline Base** job decides for both.
Without it the nested run is whole.

The scripts read `.conductor/verify.toml` through `vc_load`, which runs `conductor pipeline verify-config` (#3705), and
`aggregate-reviews.sh` and `hook-context.sh` run `conductor pipeline review-state` and `hook-context` (#3707), and
`squash-merge.sh`, `pr-body.sh` and `update-pr-smokes.sh` run `conductor pipeline commit-message` and `pr-body` (#3708), and
`detect-removed-tests.sh` runs `pipeline removed-tests` and `pr-body` (#3986, `test-detect-removed-tests.sh`), and
`accepted-tests.sh` runs `pipeline accepted-tests` (#4312, conductor 0.44.0 or later; `test-accepted-tests.sh` runs it
with `record-review-acceptance.sh`, the merge gate's `merge-gate.sh` and `record-gate-answer.sh` (#4381),
`detect-removed-tests.sh` and `aggregate-reviews.sh` on a scratch database, and has the cases of the other accepted
findings, which hold while their files stay the same, #4520), and
`detect-declared-reviewers.sh` runs `pipeline changed` (#3899, conductor 0.35.0 or later), and
the scripts that read a posted review run `pipeline posted-reviews`, through `lib-review-delivery.sh`, and `review-scope.sh`
runs `pipeline review-scope` (#4125, conductor 0.53.0 or later; the rules are conductor-core's `pipeline::posted_review` and
`pipeline::review_scope` unit tests, and `test-review-format.sh` fails when a script names the review's markers),
`check-pr-ready.sh` runs `pipeline pr-facts` through `lib-pr-facts.sh` (#4730, conductor 0.53.0 or later; the rules of its
document are conductor-core's `pipeline::pr_facts` unit tests, so a new fact gets its case there) and
`pipeline pr-ready-check` through `lib-pr-ready.sh` (#4126; the floor's unit tests are in `pipeline::pr_ready`). The rules of
the merge check are Python, and a new or changed rule gets its case in `pr_ready_rules_test.py`, which starts no process;
`test-pr-ready-rules.sh` runs that file, and rules of a repo's own through the script. The bash cases keep what the script
does with a decision, and read approvals from a scratch database (`conductor_home`, `db_run` and `db_step` in `lib.sh`), and
`submit-review.sh` runs `pipeline review-body` and `review-stop.sh` runs `pipeline review-result` (#4729, conductor 0.53.0 or
later; the rules are conductor-core's `pipeline::review_body` and `pipeline::review_result` unit tests, and
`test-review-override.sh` runs both with a Python override of `submit-review`), all through
`lib-pipeline-conductor.sh` (`workflow-diagrams.sh` runs `workflow diagram` through it too, #4283, but its tests,
`test-workflow-diagrams.sh` and a case in `test-pr-body.sh`, draw with a stub set in `WORKFLOW_DIAGRAM_CONDUCTOR`), while the tests stub `conductor` and `cargo` on `PATH`. So run.sh resolves a real conductor
once, before any test runs, and exports it as an absolute `VERIFY_CONFIG_CONDUCTOR`, which those calls use before anything
else: the caller's
`VERIFY_CONFIG_CONDUCTOR`, else in conductor-ai this checkout's `cargo build -q --bin conductor` (in CI the
**Pipeline Build** job builds it once, and each part sets the variable to that binary), else the installed `conductor` (a downstream repo's `--repo` run). It must be
conductor 0.29.0 or later; set `VERIFY_CONFIG_CONDUCTOR=/path/to/conductor` to test with another build. A test file run
without run.sh needs the variable set too. run.sh unsets every `CONDUCTOR_*` variable, so also `CONDUCTOR_BRANCH_BUILD`, the
queue's build of the base branch that `lib-pipeline-conductor.sh` and `verify.sh` ask first (#4752): the cases of that choice,
`test-pipeline-conductor.sh` and the `CONDUCTOR_BRANCH_BUILD` cases of `test-verify.sh`, unset `VERIFY_CONFIG_CONDUCTOR` and set
`CONDUCTOR_BRANCH_BUILD` themselves, to stub binaries.

```bash
.conductor/tests/run.sh                      # everything
.conductor/tests/run.sh test-fmt-fix.sh      # one file
.conductor/tests/run.sh --repo DIR           # a downstream repo's own tests (#3595)
.conductor/tests/run.sh -j 4                 # 4 files at a time (also -j4, --jobs 4)
RUN_JOBS=1 .conductor/tests/run.sh           # one file at a time
.conductor/tests/run.sh --part 1/2           # part 1 of 2 of the files (#4772)
.conductor/tests/run.sh --case "emits pr_ready" test-verify-and-merge-ready.sh  # some cases (#4784)
```

run.sh runs the test files in parallel (#3689): `-j N` files at a time, else `RUN_JOBS`, else the CPU
count; `-j 1` is the old serial run. Options come before the file names, in any order, and a value that
isn't a positive integer exits 2. Each file's output is kept apart and printed as a block (`== test-x.sh`
and its lines) in file order as soon as that file and every one before it finished, so the log, the
totals and the exit code are the same at any `-j`. The slowest files (`SLOW_FIRST` in run.sh) start
first so they don't trail at the end; add a file there when it takes much longer than the rest. run.sh
exports `RUN_JOBS`, so the extracted base's own suite in `test-pipeline-base.sh` runs as wide when
`PIPELINE_BASE_FULL=1`. Verify's `pipeline script tests` passes run.sh only the files a change can
affect and its own `RUN_JOBS` share of the cores (#4275; see pipeline/README.md); a run with no file
names still runs them all. Verify keeps a pass of them and reports it again, without running run.sh,
while nothing they read has changed: the files under `.conductor/` and `pipeline/`, the files they
name through `$REPO_ROOT/` and the conductor binary they run (#4696, pipeline/README.md). With
`script_tests_before_pr = "near"` in verify.toml, `ticket-to-pr`'s first verify passes only the files
nearest to the change and leaves the rest to CI, as `pipeline script tests (near)` (#4773,
pipeline/README.md); a file that checks a rule over all scripts is in the list `RULE_CHECKS` of
conductor-verify's `script_near.rs`, and renaming or removing one fails its test there.

`--part I/N` (#4772) runs part I of N of the files run.sh would run otherwise: the files are dealt
out one at a time in start order, the `SLOW_FIRST` files first and then the rest in file order, so
each file is in exactly one part and the slow ones are spread over the parts. The deal depends only
on the list of files, so it is the same at any `-j`; with named files it splits those. Each part
prints `part I/N: K of M test files` first, and its blocks in file order as usual. A part with no
file (3/3 of 2 files) runs nothing and passes. `I` and `N` are positive integers with `I <= N`;
anything else (`0/2`, `3/2`, `x`) exits 2. A run without `--part` is whole. CI runs the suite and
the nested base suite in two parts each ([docs/development.md](../../docs/development.md#ci-and-branch-rules));
`test-run-part.sh` covers the deal.

With `--repo DIR`, run.sh runs `DIR/.conductor/tests/test-*.sh` and sets `CONDUCTOR_PIPELINE_BASE` (its own `.conductor`) and
`CONDUCTOR_PIPELINE_REPO` (`DIR/.conductor`). A repo test sources the base's `lib.sh` with
`source "$(d=$(dirname "$0"); [ -f "$d/lib.sh" ] && echo "$d/lib.sh" || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/tests/lib.sh")" || exit 1`
(`test-run-repo.sh` covers it; `test-fetch-pipeline-base.sh` covers `.github/actions/fetch-pipeline-base`, and the base leaves it out).

The runner unsets `CONDUCTOR_*` and `FLOW_*`, then points each file's `CONDUCTOR_HOME` at an empty temp dir of its own,
so no case reads your real `~/.conductor`; a case that needs a database makes one with
`scratch_conductor_home VERSION [QUEUE] [POOL]` (a `conductor.db` at that schema, with a `marker` row and a
`config.toml`, and runkon's version tables when given) and passes it as `CONDUCTOR_HOME`. The scratch repos ignore your git config, so
results don't depend on where you run them. The tests assert markers and decisions
(approval, which finding moved), not summary wording.

## Running some cases (--case)

`run.sh --case TEXT [files]` (#4784) runs only the cases whose name contains TEXT, in the files named,
or in all files when none is named. TEXT is plain text, not a pattern: `--case 'a*b'` matches a case
named `a*b` and not `axxb`.

```text
$ .conductor/tests/run.sh --case "emits pr_ready" test-verify-and-merge-ready.sh
== test-verify-and-merge-ready.sh
PASS  ready: emits pr_ready and the same-repo linked issues
ran 1 case matching "emits pr_ready"; the other cases were skipped
```

- Exit 0 when every matching case passed, 1 when one failed, and 2 when no case matches (with
  `no case matches "TEXT"` on stderr). `--case` with `--part` is refused with 2 as well.
- A file without a matching case prints nothing. There is no `passed: N, failed: M` line: the run
  ends with the `ran …` line.
- `lib.sh` skips the other cases: a `DEBUG` trap under `extdebug` skips their commands, but their
  function definitions, plain assignments (`name=…`, `export`, with their `$(…)`), `source` lines,
  `for` headers and calls of a function that calls `case_begin` still run, because later cases use
  them. A loop in a skipped case is ended.
- Before its first case the file moves to an empty folder outside any git repo, so a case can't reach
  your checkout when the `cd "$repo"` of a skipped case before it didn't run.

**Its limit.** A case can use what an earlier one made, such as its scratch repo or its stub, and that
case didn't run. Such a case stops with an error, mostly `unbound variable`. So when a case fails,
the `ran …` line is followed by one last line:

```text
a case can depend on an earlier one: run the whole file before you trust this failure
```

`--case` is for working on a test. Verify, the release and CI run whole files, and a `--case` run
can't pass for one, since it has no `passed:` line.

## The private-name check

conductor-ai is public, so `scripts/check-private-names.sh` (#4195) fails when a tracked file's
contents or path holds one of the owner's private downstream repo names or ticket keys. The names
are private too, so the list is never committed: the script reads `$CONDUCTOR_PRIVATE_NAMES` when
set, else `~/.conductor/private-names.txt` (under `HOME`, not `CONDUCTOR_HOME`). It holds one
case-insensitive extended regex per line; `#` comment lines and blank lines are ignored. Without a
list, or with an empty one, the check prints `skipped:` and the path, and passes, so it does nothing
in CI or on another machine. verify runs it on every PR (a `[[test_when]]` entry for `**` in
`.conductor/verify.toml`), and its output lands in the PR body, so it is redacted: a hit prints its
path and line and the number of the pattern it matched, never the text, and any part of a path that
matches is printed as `<redacted>`. Run it by hand with `scripts/check-private-names.sh`.

## Adding a case

Add `case_begin "name"`, run the script with `run_script NAME VAR=value ...`, then assert with
`assert_exit`, `assert_marker`, `assert_no_markers`, `assert_jq '<jq over FLOW_OUTPUT>'`,
`assert_context_contains`, `assert_stderr_contains` or, for scripts that print plain text,
`assert_stdout_contains` / `assert_stdout_not_contains` (see `lib.sh`). New decision logic in a script
needs a case that fails without it.

Temp files: `lib.sh` gives each test file its own temp dir, `TEST_TMP`, and points `TMPDIR` at it while
the file runs, so `scratch_dir`, every `mktemp` and the scripts under test create their files there, and
the file's EXIT trap removes it (#3687). Never write temp files to a hard-coded `/tmp`. `die` prints its FAIL line to stderr, so a failed `x=$(scratch_dir)` never
captures the message as a path, and when it runs in a subshell it stops the whole test file, not only
the subshell (#3702): it sends the file's main shell `USR1`, which `lib.sh` traps as `exit 1` (the EXIT
trap still cleans up), and stops the subshells in between, so no wrapper goes on with an empty path. Don't
trap or ignore `USR1` in a test file.

A test file loads its libraries with `|| exit 1` (#4784): `source "$(dirname "$0")/lib.sh" || exit 1`,
and the same for `lib-verify-and-merge.sh` and the script libraries it sources at top level. An excerpt
of a test file, run from `/tmp` without `lib.sh`, went on without `die` and `scratch_repo`; `cd ""`
left it in the real checkout, and it pushed to GitHub. run.sh fails a file whose `source` or `.`
line of a `lib.sh` or `lib-*.sh`, at the start of a line, lacks it, and names the file; a repo test
(`--repo`) gets a `WARN` line instead. `lib.sh` and run.sh export `GIT_ALLOW_PROTOCOL=file`, so git in
the tests reaches only local folders: a fetch or push to an `https`, `ssh` or `git@host:` URL fails
with `transport '…' not allowed`, while a URL that is only read still works. A setup helper that makes
a repo or folder path (a `new_case`) calls `need_path PATH WHAT` on it before the first `git`, `cd` or
`mkdir`, as `commit_file` does: it dies on an empty path or one that isn't a folder. Run a single case
with `run.sh --case`, never a copy or an excerpt of a test file.

`run.sh` runs
the whole suite inside a run dir of its own (`pipeline-test-run.*`), and each test file in its own slot
of it, `slots/<n>/`: `home/` is the file's `CONDUCTOR_HOME`, `tmp/` its `TMPDIR`, plus its output and
exit code. It fails with `temp leak: <path> (test-x.sh)` when a test file leaves anything in its slot's
`tmp/`, `temp leak: <path>` for anything else left in the run dir, whether the tests passed or not, and
for a new `pipeline-test*` entry in the real temp dir when no other `run.sh` ran at the same time (#4223).
Each run logs its start in `pipeline-test-runs.log` in the real temp dir; a run that overlapped another
prints such an entry as `WARN  temp entry, maybe another run's ...` and doesn't count it, since it may be
the other run's. A test file run directly, outside `run.sh`, isn't logged (`test-run-repo.sh`). Since files run at the same time, a test must not
rely on state another file can touch: no fixed paths, no ports, no global git config (`lib.sh` sets
`GIT_CONFIG_GLOBAL=/dev/null`) and no writes to the real `$HOME` (point the script's override variable,
such as `CARGO_HOME` or `FINISH_WEB_LOG`, at a scratch dir). A `run.sh` stopped with INT or TERM stops the running test files, removes its run
dir and exits 130 or 143, at `-j 1` and in parallel (#3692, `test-run-repo.sh`).

Never pipe into a grep that stops reading early (`-q`, `-l`, `-m`, `--quiet`, `--silent`,
`--files-with-matches`, `--max-count`) in a script, library or test that runs under `set -o pipefail`
(#3692). grep exits at its first match, the writer gets SIGPIPE and exits 141, and pipefail makes the
pipeline fail, so an `if` reads a match as no match, at random. Read one variable with a here-string
(`grep -q pat <<< "$v"`), or let grep read everything (`... | grep pat >/dev/null`). `test-script-lint.sh`
fails on such a pipe in any `scripts/*.sh` or `tests/*.sh` file with a `set ... pipefail` line, and in
every `lib*.sh` (a sourced library runs under its caller's options), naming the file and line.

A history too large for the environment (#4413): on Linux a `PRIOR_CONTEXTS` over 131,072 bytes
arrives as `PRIOR_CONTEXTS_FILE`, with `PRIOR_CONTEXTS` unset ([pipeline
README](../../pipeline/README.md#large-step-values-prior_contexts_file)). `big_compare HISTORY RUNNER
[ARGS...]` (`lib.sh`) runs `RUNNER ARGS PRIOR_CONTEXTS=HISTORY`, then the same runner with HISTORY padded
to 300,000 bytes or more (`big_history`, an extra entry of a step no script reads) in
`PRIOR_CONTEXTS_FILE`, and fails the case when the exit status, the FLOW_OUTPUT or `$BIG_SNAPSHOT` (a
command run after each, such as the stub's calls; `$BIG_RESET` runs before each) differ. The second run
has an exec guard (`big_exec_guard`) first on PATH: shims for `jq`, `gh`, `git`, `cat` and `conductor`,
and `VERIFY_CONFIG_CONDUCTOR` pointed at one, that fail and log any argument or environment string over
the limit, so a too-large string is caught on every OS and not only by Linux's "Argument list too long".
The runner must end in `run_script`, which reads the file and guard from `run_with_prior_file FILE GUARD
RUNNER [ARGS...]`; use that directly for a file that can't be read. `test-env-value.sh` tests the
`env_value` helper itself, and `test-prior-contexts-reads.sh` fails when a script reads `PRIOR_CONTEXTS`
without `env_value`, exports it unguarded or gives it to `jq` as an argument or `env.`.

Beware bash 3.2: a `\"` inside a single-quoted jq program nested in `"$( )"` loses its backslash.
Pass JSON strings with `jq --arg`.

## Stubbing gh

`test-submit-review.sh` puts a stub `gh` first on `PATH` (`write_stub`). Files in `$GH_STUB_DIR`
drive it: `user` (without it `gh api user` fails like a GitHub App token), `author`, `poster`,
`reviews.json` (one JSON array per page; `gh pr review` appends to the last) and `drop_post`. The `test-verify-and-merge-*.sh` files share their own stub, in `lib-verify-and-merge.sh`, driven by `pr.json`, `reviews.json`, `checks.json` (or a `checks.seq/` directory of numbered files consumed one per call, the last repeating) `run.json`, `jobs.json`, `jobs.2.json` and `job.log` (the Actions run behind a failing check, #4304; `gh run rerun` calls are logged to `reruns`) and `issues/N` (the content `FAIL` makes `gh issue view N` fail), which logs `gh pr merge`, `gh pr comment` and `gh issue close` calls, and saves the body file of `gh pr edit` to `edited` (a `edit_fail` file makes it fail, and `comment_fail` makes `gh pr comment` fail). `test-ci-rerun.sh` has a smaller one for `lib-ci-rerun.sh` and `wait-for-pr-checks.sh` (which failed checks are rerun once, #4304), driven by `checks/N`, `checks.rerun/N`, `runs/<id>/`, `logs/<job>` and `annotations/<job>`; the logs, job list and workflow file in `fixtures/ci-rerun/` are trimmed from real CI runs.
It strips `--repo`/`-R` and logs every call that came without it (but `repo view`) to `norepo`, so a case asserts the file is empty; a call without `--repo` fails when the cwd is gone, like real `gh`. `views` logs the number of each `gh issue view`, and an `rm_on_merge` file holding a directory makes `gh pr merge` remove it, to simulate a worktree cleaned up under the run. A call
the stub doesn't know fails, so a test can't reach the network. `test-reuse-review.sh` has a smaller stub (`review.json` for one review, `reviews.json` for the list). `test-merge-and-close.sh`, `test-check-mergeability.sh` and `test-comment-ticket-assessment.sh` each have a small stub of their own: a `*.fail` file (`pr_view.fail`, `merge.fail`, `close.fail`, `comment.fail`, `fail.all`) makes that call print a recognisable `gh stub: HTTP …` error and exit 1, and `calls` logs every call. For the idempotent comments (#3538), those stubs also keep the issue's comments in `comments.json` (`comments.fail` makes the listing fail), `issue close` sets `issue_state`, and `test-comment-ticket-assessment.sh` logs `gh api -X PATCH` to `patched` (`patch.fail` fails it). `test-sync-with-base.sh` needs no stub: it uses real git with a local bare origin. `test-push.sh` does too, with a second clone that pushes to the feature branch for the stale-lease cases. `test-push-and-pr.sh` does the same and stubs only `gh`: `pr create` writes its arguments one per line to `create_args` and its body to `created_body`/`body`, `pr edit` saves the body it received to `edited`, and `create.exists`, `create.fail` and `edit.fail` make those calls fail. Copy one for another script that calls `gh`.

### Adding a stub without a new script per case

Write a stub once per test file and give each case a symbolic link to it (#4739). macOS checks a newly
written script at its first start, which takes about 60 ms, and 53 ms for a copy of a script that has run;
a link to one that has run starts in 3 ms. A stub written anew in each case pays that in each case.

In `lib-verify-and-merge.sh`:

1. Write the stub in `write_shared_stubs`, to `$SHARED_STUBS/<name>`. It must have the same text for every
   case: what differs goes in files of the case's stub folder, which the stub reads through `$GH_STUB_DIR`.
2. Link it into the case's `bin/` with `ln -sf "$SHARED_STUBS/<name>" "$stub/bin/<name>"`: in `write_stub` when
   every case needs it, or in a helper of its own, like `so_conductor`.

A case that wants another stub replaces its link (`rm "$stub/bin/gh"`, then write the new file, or `ln -sf`).
It never writes through the link, which would change the stub of every later case; the shared stubs are
read-only, so such a write fails.

The repository and its bare origin are made once per file too (`make_template`). `new_case` copies both and
sets the copy's own `origin` URL, so a case can commit and push without another case seeing it.
`test-lib-verify-and-merge.sh` tests this.

## Stubbing cargo

The stub `cargo` in `test-verify.sh`, `test-analyze-lint.sh` and `test-verify-config.sh` also answers `cargo metadata`
(from `$CARGO_STUB_DIR/crates`, lines `name dir`, or a failure while `metadata_fail` exists). Each scratch repo gets its
own `.conductor/verify.toml` (`test-verify.sh` writes a copy of conductor-ai's, `REPO_CONFIG` replaces it, an empty one
means no file): never read conductor-ai's real file from a test, since the pipeline base leaves it out.

`test-verify.sh` runs `verify.sh` in scratch repos with a stub `cargo` first on `PATH`. The stub logs
its arguments to `$CARGO_STUB_DIR/calls`, and a `fail_build` file there makes `cargo build` fail. Each
scratch repo commits a **fake** `.conductor/tests/run.sh`, which is what verify runs, so the real suite
never recurses into itself. The stub's `run` branch also answers the smoke call
`workflow validate <name> --dry-run` (from `smoke-workflows.sh`) with a JSON pass object (run ID `01TESTPASS`),
or a JSON fail object (`01TESTFAIL`) while a `fail_smoke` file exists. It answers the guard's
`pipeline schema-versions` with the script `write_schema_versions_stub` (`lib.sh`) writes. `bump_schema` and
`bump_runkon_schema` files make the stub build raise conductor's or runkon-queue's schema in the database, for the tripwire.
A `nextest` call with `-E` is a rerun of changed tests (#3485): the stub counts it in `rerun_count` and fails
it when `flaky_on` holds that number (naming the test in `flaky_name`, with the status in `flaky_status`, default `FAIL`).
A `pass_nextest` file is the output of a passing (non-rerun) nextest call, for the leaky-test cases (#3535); `fail_nextest` is the failing one.
Which checks run for which changed files is decided by `conductor pipeline verify-plan` (#3706), so those cases
live in Rust (`conductor-verify/src/pipeline/verify_plan/tests.rs`) over plain path lists; `test-verify.sh` keeps
the cases that run the plan (failures, the signature, reruns, the smokes, the config errors, the unknown-diff
fail-safe and the fallback for a conductor without the subcommand). The plan runs on the real
`VERIFY_CONFIG_CONDUCTOR`, which calls the stub `cargo metadata` from the same `PATH`.

Command mode (`[commands]` in verify.toml, #3625) has cases in `test-verify-config.sh` (the parser, labels and the
cargo-only key conflicts), `test-verify.sh` (stub `cmd-ok`/`cmd-fail` commands that log to `$CARGO_STUB_DIR/cmds`),
`test-analyze-lint.sh` (`lint-ok`/`lint-fail`, logging to `calls`) and `test-fmt-fix.sh` (`fixer`/`fixer-fail` and a
`cargo` stub that logs any call, on the `PATH` of those cases only, so they need no crate). Each asserts that no cargo
ran. `test-precheck-tests.sh` covers the precheck's command-mode skip (and that no `[commands]`, no verify.toml and a config error take the cargo path) with a `cargo` stub that logs its calls.

`test-smoke-workflows.sh` covers `smoke-workflows.sh` (changed-file and caller detection (transitive), made by
`verify-plan --smokes-only`, and a `SMOKE_PLAN` file, with `SMOKE_DETECT_ONLY=1`; result classification with a stub `conductor` set through `SMOKE_CONDUCTOR`, driven by
`$SMOKE_STUB_DIR/<workflow>.out` (the JSON the real CLI prints with `--json`) and `.rc`, logging its arguments to `calls`) and `update-pr-smokes.sh`
(a stub `gh` driven by `body.md` and `fail_edit`, writing the edited body to `edited.md`).

`test-schema-diagram.sh` has its own small cargo stub: it logs to `$CARGO_STUB_DIR/calls`, writes `$CARGO_STUB_DIR/diagram` (when present) to `docs/diagrams/database-schema.mmd` on `run`, and fails while a `fail_gen` file exists.

## Recording an aggregator fixture

`fixtures/aggregate/recorded-*.json` are `PRIOR_CONTEXTS` rebuilt from a real `review-pr` run,
read-only; `*.expect.json` holds the key fields the script produced (reviewed after the fact).

```bash
sqlite3 -readonly ~/.conductor/conductor.db -json "
  select step_name as step, iteration, context_out as context, markers_out as markers,
         structured_output, result_text
  from workflow_run_steps
  where workflow_run_id = '<run id>' and status = 'completed'
    and (step_name like 'review-%' or step_name in ('validate-workflows','fetch-pr-replies'))
    and step_name != 'review-aggregator' order by position" |
jq '[.[] | .markers = ((.markers // "[]") | fromjson)
     | if .structured_output == null and ((.result_text // "") | test("<<<FLOW_OUTPUT>>>")) then
         .structured_output = (.result_text | capture("<<<FLOW_OUTPUT>>>(?<j>[\\s\\S]*?)<<<END_FLOW_OUTPUT>>>").j | fromjson | tojson)
       else . end | del(.result_text)]' > fixtures/aggregate/recorded-<name>.json
```

`recorded-merged-duplicates` (#3482) is #3475's round 1 (review-pr run `01M89SQ351P6261W28Z6PB73YG`):
the old script reported 4 blocking findings, and the merge makes it 3. The loop projects
`also_raised_by` when a finding has one.

Trim reply bodies, and skim for anything private before committing. Only record runs of this repo.
