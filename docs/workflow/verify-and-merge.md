# verify-and-merge

Checks that a PR conductor has already reviewed is ready, runs it against its issue's acceptance criteria, posts the evidence on the PR, and squash-merges it. Run it from the PR's worktree:

```bash
conductor workflow run verify-and-merge <repo> <worktree>                    # merges after verification
conductor workflow run verify-and-merge <repo> <worktree> --input confirm=true   # always asks a person before the merge
conductor workflow run verify-and-merge <repo> <worktree> --input auto_rereview=false   # stop after a base merge or a conflict, as before
conductor workflow run verify-and-merge <repo> <worktree> --input wait_for_checks=false   # refuse while required checks are running, as before
conductor workflow run verify-and-merge <repo> <worktree> --input sign_off=true   # accept a COMMENT review (a withheld approval) without a gate
conductor workflow run verify-and-merge <repo> <worktree> --input ask_sign_off=true   # ask about a COMMENT review at the gate, as the queue does
conductor workflow run verify-and-merge <repo> <worktree> --input auto_fix=false   # stop after a failed verification without a fix attempt, as before
```

The [milestone queue](../queue.md) runs it for each approved item, one at a time per repo and base. It passes `ask_sign_off=true` when the workflow has that input, and `sign_off=true` after `conductor queue approve`.

It ships as the embedded template `verify-and-merge` (`conductor_instantiate_template`), with the `prepare-merge` and `merge-prepared` templates it calls; conductor-ai's own copies are in `.conductor/workflows/`.

## Two parts

Since template 2.0.0 (#4216) verify-and-merge is a wrapper around two workflows, and its inputs and outputs are as before:

1. **`prepare-merge`** does everything that doesn't need the latest base: `check-pr-ready`, a base merge and its re-review, resolving a conflict at the start, the suites after a base merge, `verify-acceptance` with its one fix, the CI wait, the report, the Summary, and the `human_review` gate with its answer. Every gate a person answers is in it, or in a workflow it calls. Its last step, `record-prepared`, posts a `## Prepared for merge` comment on the PR (not in the body, which anyone who can edit the PR could forge; `read-prepared` only trusts a comment from a collaborator or the review bot): a line a person reads ("Verified at `<head>` against `<base>` `<sha>` by run `<id>`: N criteria pass, …") and three hidden markers, `<!-- conductor:prepared-head SHA -->` (the head it prepared), `<!-- conductor:prepared-base SHA -->` (the newest base commit that head contains) and `<!-- conductor:prepared-evidence … -->` (base64 JSON: the linked issues, the required checks, whether the review was withheld and the sign-off, the criteria accepted unverified, whether a person was asked, the verdict and each criterion's status, and the run). A new prepare's comment replaces the older one. The squash commit doesn't take it. `record-prepared` fails, rather than record less, when `ACCEPTED_UNVERIFIED` isn't a JSON array or a `verify-acceptance` report can't be read.
2. **`merge-prepared`** is the short tail, with no gate and no call to another workflow, so it never waits for a person and no agent commits anything in it. `read-prepared` reads the markers, and `sync-base` brings in the latest base:
   - **The base hasn't moved:** it posts the verification (`post-prepared`) and squash-merges, without running `verify` again.
   - **The base moved and merges without conflict:** it pushes the merge and runs the `[[test_when]]` suites the incoming base touches (`merged-base-suites`), `verify` (verify.sh, which runs the checks and the suites the PR's own diff matches) and the CI wait (`wait-for-merged-checks`) on the merged head, but not `verify-acceptance`. Then it posts and merges.
   - **Otherwise it doesn't merge,** and ends without failing, with a `prepare_again` output from `prepared-outcome`: `prepare_again` (`"true"`), `reason`, `files` (the conflicting files) and `checks` (the failing suites and checks). The reasons are `conflict` (the base conflicts, or a merge of the base on the branch holds changes made by hand; nothing new is pushed), `failed_after_base` (a suite, `verify` or a required check fails on the merged head, whatever caused it), `head_moved` (the PR has commits that weren't prepared, or was rebased or force-pushed) and `not_prepared` (the PR has no readable record).
3. **`verify-and-merge`** calls `prepare-merge` with its six inputs, then `merge-prepared`. When that ends with `prepare_again`, it stops with the reason (`stop-prepare-again`): `not merged: <base> moved and conflicts with the branch in: …; run verify-and-merge again to prepare it again`. The milestone queue keeps running verify-and-merge for now.

**A behaviour change:** before 2.0.0, a base that conflicted after the gate was resolved by an agent, reviewed and verified again in the same run, and a suite failure after the gate stopped the run. Both now stop with "prepare again", and a new run prepares the PR again, with its fix and, when needed, a person.

## Steps

The steps up to `record-prepared` are `prepare-merge`'s, the rest `merge-prepared`'s and the wrapper's. A step that `--from-step` names on a run of verify-and-merge is one of the wrapper's own: `workflow:prepare-merge` or `workflow:merge-prepared`.

| Step | What it does |
| --- | --- |
| `check-pr-ready` | Refuses unless the PR can be verified and merged (below). Emits `pr_ready` (or `base_merged`, `base_conflicts`, `needs_rereview` or `checks_pending`, below) with `pr_number`, `pr_title`, `base_branch`, `head_sha`, `rereview_since` (empty unless `needs_rereview` or `base_conflicts`, and empty for [a sign-off finding a person answered](#a-sign-off-finding-a-person-answered)), `rereview_scope` (`review-pr`'s scope: `incremental`, or `full` for that sign-off finding; with `base_conflicts`, `resolution` or `full`, see [A conflict at the start](#a-conflict-at-the-start)), `conflict_files` (empty unless `base_conflicts`), `pr_url`, `review_withheld` and `withheld_files` (see "Sign-off"), `linked_issues` and `required_checks`. When gh reports no required checks, or no checks at all (a repo with no CI, #3782), it reads them again up to `EMPTY_CHECKS_POLLS` times (default 8), `EMPTY_CHECKS_INTERVAL` seconds apart (default 15), about 2 minutes, because right after a push GitHub hasn't registered them yet (#3642). Checks that appear are handled as usual; a repo with none continues after the window with a warning, or at once when it says its PRs run no CI (see "Repos whose PRs run no CI"). The recheck steps set `EMPTY_CHECKS_POLLS=0`, because `wait-for-pr-checks` has already waited before each. |
| `iterate-pr` | Only after a base merge (this run's or an earlier one's): re-reviews the new head and fixes what it finds. |
| `wait-for-pr-checks` | Only after a base merge (this run's or an earlier one's): polls the required checks on the new head until they pass, one fails, or 45 minutes pass. When none are reported and none were named before, it passes with a warning after `EMPTY_GRACE` seconds (default 300), or at once when the repo says its PRs run no CI. It doesn't wait for checks that aren't required, and a failing one doesn't stop the merge, but the step's context names each with its link (#4105), here and in the other steps that run this script. |
| `review-pr` | Only on `needs_rereview`: an incremental review (`scope=incremental`, `since=<last reviewed commit>`) of the commits since the last review, and whether each blocking finding of that review is fixed; or, for [a sign-off finding a person answered](#a-sign-off-finding-a-person-answered), a review of the whole PR (`scope=full`). No triage or fixing. |
| `wait-for-rereview-checks` | Only on `needs_rereview`: `wait-for-pr-checks.sh` again, on the new head. |
| `recheck-after-rereview` | Only on `needs_rereview`: `check-pr-ready` again, with `AUTO_REREVIEW=false` and `WAIT_FOR_CHECKS=false`, so it needs an All Clear review on the new head. |
| `resolve-base-conflict` | Only on `check-pr-ready.base_conflicts` (see "A conflict at the start"): a workflow that runs the `resolve-base-merge` agent, `push-base-merge` and `review-pr` of what changed since the last review in the PR's files (or of the whole PR with `[review] rereview_after_conflict = "full"`). `prepare-merge` then runs one `iterate-pr` round when that review has a blocking finding. |
| `wait-for-start-conflict-checks` | Only on `check-pr-ready.base_conflicts`: `wait-for-pr-checks.sh` on the resolved head. |
| `recheck-after-start-conflicts` | Only on `check-pr-ready.base_conflicts`: `check-pr-ready` again, with `AUTO_REREVIEW=false`, `WAIT_FOR_CHECKS=false`, `SIGNED_OFF=false`, `DEFER_BASE=true`, `POST_CONFLICT=true` and no `WORKFLOW_RUN_ID`, so the review must be All Clear on the resolved head (or on the head the fix round pushed). A review that isn't refuses with that rule: after a conflict an agent resolved, the review on the resolved head must be All Clear; earlier acceptances don't count. Run `iterate-pr` to fix or answer the findings. |
| `recheck-pr-ready` | Only after a base merge (this run's or an earlier one's): `check-pr-ready` again, with `AUTO_REREVIEW=false` and `WAIT_FOR_CHECKS=false`, so it confirms the new review is on the head and All Clear. With `DEFER_BASE=true` a base that moved again doesn't refuse; `merge-prepared` merges it in. |
| `merged-suites` | Only when the branch holds a merge of its base (check-pr-ready's `merged_from`): runs the path-triggered `[[test_when]]` suites that the PR or the merge touches on the merged head, with `ON_FAIL=report` (see "Path-triggered suites after a base merge"). A failure emits `suites_failed` and a failed report, `suite_report`; a pass emits `suites_passed` and `suites_head` for `verify-acceptance`. Without one it does nothing. |
| `verify-acceptance` | Skipped on `merged-suites.suites_failed`. An agent reads the linked issue's acceptance criteria and the diff, follows `.conductor/verify-recipe.md`, builds and exercises the branch, and returns a status with evidence per criterion (see "Criteria that need a person"). It changes nothing. |
| `wait-for-pending-checks` | Only on `checks_pending`, after `verify-acceptance`, so CI runs while the agent verifies (#4187): `wait-for-pr-checks.sh` again, polling until the required checks pass, one fails, or 45 minutes pass. A failing check stops the run here, before the report is posted. |
| `recheck-after-checks` | Only on `checks_pending`, after the wait: `check-pr-ready` again, with `AUTO_REREVIEW=false` and `WAIT_FOR_CHECKS=false`, so a push during the wait refuses and the report for the old head is never used. |
| `post-verification` | Reads `verify-acceptance`'s report from `prior_contexts` (`PRIOR_CONTEXTS`, the last entry of that step), because after the wait `prior_output` is the recheck's output; without one it reads `PRIOR_OUTPUT`. With a failed `suite_report` (`SUITE_REPORT`), that is the report: it is posted, saying the criteria weren't checked, and handled like any failed verification. Refuses if the head moved or the agent left changes in the worktree (naming the files), posts the report as a PR comment (with the verifier's smaller defects under "Other defects"), and stops the run when verification failed or was incomplete (a required check was cut short and nothing failed). With `auto_fix` on, a failure emits `try_fix` and `first_verification` instead of stopping (see "One fix after a failed verification"). |
| `fix-failed-verification` | Only on `try_fix`: a workflow that runs the `fix-acceptance` agent, `check-acceptance-fix`, `verify`, `push-acceptance-fix` and an incremental `review-pr` of the new commits. |
| `wait-for-fix-checks` | Only on `try_fix`: `wait-for-pr-checks.sh` on the fixed head. |
| `recheck-after-fix` | Only on `try_fix`: `check-pr-ready` again, with `AUTO_REREVIEW=false`, `WAIT_FOR_CHECKS=false` and `DEFER_BASE=true`, so the review of the fix must be All Clear. |
| `reverify-acceptance-fix` | Only on `try_fix`: a workflow that runs the suites again on the fixed head after a base merge (`fixed-suites`, `suites_from` = `merged_from`), then `verify-acceptance` again unless they failed, and `post-fixed-verification`, which posts the second report and stops the run when it fails. |
| `check-summary` | Decides whether the PR's `## Summary` may be stale (see "The Summary"). Emits `summary_stale` or `summary_current`; with no `## Summary` section it is current. |
| `refresh-summary` | Only on `summary_stale`: an agent (Sonnet) checks the Summary against `origin/<base>...HEAD` and the commits since the PR opened, and returns "still accurate" or a rewrite in the same style. It edits nothing. |
| `update-pr-summary` | Only on `summary_stale`: writes the rewrite into the PR body and sets the head marker. A failed edit stops the run before the merge. |
| `merge-gate` | Decides whether the run asks a person before the merge: a criterion needs one, the review was withheld, or `confirm` is set. Emits `ask_person`, the gate's prompt (`merge_gate_prompt`) and `asked_sign_off`. Fails the run when it can't read the report. |
| `human_review` | Only on `ask_person`: the one gate before the merge, open for 72 hours. |
| `record-approval` / `record-rejection` | After the gate: `record-gate-answer.sh` posts the answer and the note on the PR. A rejection then stops the run. An approval emits `signed_off_sha`, the head, when the gate asked about a withheld review. |
| `record-prepared` | The last step of `prepare-merge`: refuses when the PR head, the local head and the verified head differ or the tree has changes, and otherwise posts the `## Prepared for merge` comment (see "Two parts"). Emits `prepared_head` and `prepared_base`. |
| `read-prepared` | The first step of `merge-prepared`: finds the PR, refuses a draft, a closed PR or a release PR into the default branch, and reads the markers of the newest trusted record comment. Emits the PR's number and base, `prepared_head` and the evidence; no readable record emits `prepare_again` with `not_prepared`. |
| `sync-base` | With `PREPARE_AGAIN=true`: merges the latest base into the prepared head and pushes (see "When the base moved while the gate waited"). Emits `base_synced` with `synced_from`, `prepare_again` with a reason, or neither, and the head to merge. |
| `merged-base-suites` | Only on `base_synced`: `merged-suites.sh` with `ON_FAIL=report` and sync-base's `synced_from`. |
| `verify` | Only on `base_synced`: verify.sh itself on the merged head (not the verify workflow, whose agents would commit fixes). Its result feeds the PR's `## Verification`. |
| `wait-for-merged-checks` | Only on `base_synced`: `wait-for-pr-checks.sh` with `ON_FAIL=report`, so a failing check or the timeout emits `checks_failed` and `failed_checks` instead of stopping. |
| `prepared-outcome` | Reads the steps above and emits `prepare_again`, `reason`, `files`, `checks` and `base_moved`. |
| `post-prepared` | Unless `prepare_again`: posts the merge's short verification, which names the prepared head and the merged one and says whether the base moved and `verify` passed on it. Posted once per merged head. |
| `squash-merge` | Squash-merges with subject `<title> (#PR)` and a body of the PR's Summary (minus HTML comments and sentences naming a local path: a `/Users/` or `/home/` directory, a `.git/worktrees/` path or a `PLAN.md` path), a `Closes #N` line per linked issue and the commits' `Co-Authored-By` and `Claude-Session` trailers, deduplicated; `conductor pipeline commit-message` (conductor-core's `pipeline::commit_message`, conductor 0.29.0 or later) builds the message, and an older conductor merges nothing (#3708). Refuses a withheld review without a `signed_off_sha` (#3846). Pins the head with `--match-head-commit`. Just before the merge it reads the head's required checks again and refuses when one is failing or still running, so checks that registered late are never merged untested; an empty list (no required checks, or no CI at all) merges with a warning (#3642, #3782). Since 2.0.0 it runs in `merge-prepared`, unless `prepare_again`, with the review and sign-off values from the record. After the merge it closes the linked issues that are still open. GitHub closes them itself only after a merge into the default branch, so there it polls first (`CLOSE_POLL_LIMIT` reads, default 12, `CLOSE_POLL_INTERVAL` seconds apart, default 15). For any other base it reads each issue once and closes the open ones straight away (#3812). An issue that is already closed is left alone, with no comment, so a `close-linked-issues.yml` workflow can run alongside. If the default branch can't be read, it warns and polls. |
| `stop-prepare-again` | The wrapper's, only on `prepared-outcome.prepare_again`: stops the run with the reason. Its text never says "a person must approve", so the queue doesn't read it as a sign-off request. |

While `verify-acceptance` runs, it echoes one `[PROGRESS] n/m <criterion>: <status>` line as each criterion is settled, and `conductor_get_run` shows the latest count under the step (#3811). The count is provisional: only the step's output decides. A repo that overrides the brief without these lines shows no count.

## Criteria that need a person

`verify-acceptance` gives each criterion one of five statuses (#3778):

| Status | Meaning | The run |
| --- | --- | --- |
| `pass` | The agent ran something that shows it | goes on |
| `fail` | It did not hold | refuses, with no gate, unless the fix agent can't show it either way (see [A criterion the fix can't prove](#a-criterion-the-fix-cant-prove)) |
| `deferred` | The PR's `## Decisions` records an approved deferral | goes on |
| `after_merge` | It can only be true or checked once the PR is merged, for example "the file is on `main`". The report marks it "after the merge" | goes on |
| `needs_person` | Someone could check it before the merge but the agent can't: a check on a phone, a sign-in, a judgement about how something looks | asks at the gate |

The agent tries to verify a criterion first. A status the scripts don't know counts as `needs_person`, so it asks instead of merging. That includes `not_verifiable`, which briefs older than template 1.8.0 write for both cases: a repo that overrides `verify-acceptance.md` gets a gate for its after-merge criteria until it updates the override. The rule is in `lib-criteria.sh`, shared by `post-verification.sh` and `merge-gate.sh`.

A criterion that only a person can check should say so in the issue, for example "checked by a person on a device before the merge". `qualify-ticket` accepts such a criterion, and flags one the pipeline can't meet before the work starts (#3871; see [Qualifying a ticket](../../pipeline/README.md#qualifying-a-ticket)).

**The gate.** When a criterion needs a person, when the fix agent couldn't show whether the only failed criterion holds (see [A criterion the fix can't prove](#a-criterion-the-fix-cant-prove)), when a withheld review has to be signed off (see [Sign-off](#sign-off)), or with `confirm=true`, the run stops once at `human_review`, after the report is posted and the Summary refreshed. Its prompt has everything that applies: the changed pipeline files, and each `needs_person` criterion with what to check, so it can be answered from a phone. With none of these, the run merges without a gate.

- **Approve** (`conductor workflow gate-approve <run_id> --step-id <step_id>`, or `gate-feedback` to add a note): the run squash-merges, after it merged in a base that moved meanwhile. In the queue it first waits until no other merge into the same repo and base is running.
- **Reject** (`conductor workflow gate-reject <run_id> --step-id <step_id> --feedback "<note>"`): the PR stays open and the run ends stopped with `not merged: rejected at human_review: <note>`. In the queue, the item fails with that reason.

Either answer is posted on the PR with its note. An approval that can't be posted fails the run before the merge, and a resume tries again. A rejection that can't be posted only warns, and still stops the run.

A rejected gate stays rejected: a plain resume refuses again. To be asked again, resume with `--from-step human_review`, or start a new run (`conductor queue retry` for a queue item), which also verifies again.

## When the base moved while the gate waited

While the gate waits, the [milestone queue](../queue.md#a-merge-that-waits-at-a-gate) merges other PRs, so after the answer the branch may no longer contain its base (#3855). Since 2.0.0 (#4216) that is `merge-prepared`'s: `sync-base`, with `PREPARE_AGAIN=true`, looks at what changed since the prepared head:

| What changed | The run |
| --- | --- |
| nothing | posts the verification and squash-merges, without running `verify` again |
| the base moved and merges without conflicts | merges the base in, pushes, runs the suites, `verify` and the CI wait on the new head, then posts and squash-merges. No new review, `verify-acceptance` or question |
| the base conflicts | doesn't merge it and pushes nothing new: `prepare_again`, `conflict`, with the files. The wrapper stops; a new run of verify-and-merge resolves the conflict at the start, reviews and verifies again, and asks again when it must |
| somebody merged the base into the PR by hand | a clean merge is handled like the second row. One with resolved conflicts or other edits in it is `prepare_again`, `conflict` |
| a suite, `verify` or a required check fails after the base moved | `prepare_again`, `failed_after_base`, with the failing checks |
| any other new commit, or a rebased or force-pushed head (also one that only drops commits) | `prepare_again`, `head_moved`: the answer was about other code |

- **The answer stands after a clean base merge,** for the criteria and for a sign-off: the evidence on the PR carries them, and `squash-merge` reads the sign-off from it.
- **Nothing after the gate is resolved or verified again with an agent.** Before 2.0.0 a conflict here was resolved, reviewed and verified again in the same run (`rereview-resolved-base` and `reverify-resolved-base`, which stay in the pipeline base unused), and a suite failure stopped the run. Both now go back to `prepare-merge`.
- **A gate inside `iterate-pr`** (after a base merge at the start of the run) also lets other merges pass. `recheck-pr-ready` then leaves a moved or conflicting base to `merge-prepared`, also when the run never reaches `human_review`.
- **The queue lets other merges pass a waiting run** only when its workflow calls `merge-prepared` or has a step named `sync-base` (conductor 0.38.0 or later reads the call), and it classifies the gate of the `prepare-merge` child run as the merge's sign-off or check.
- **`verify` runs in the merge's place** whenever the base moved, so a merge into a busy base can take as long as the repo's checks.
- **Clean merges are recognized with git 2.38 or later.** An older git treats a base merge it finds on the branch as edited.
- **Known gap:** GitHub runs no PR checks on a branch that conflicts with its base. When `iterate-pr` pushes a fix after its gate and the base conflicts by then, `wait-for-pr-checks` times out after 45 minutes and the run stops.

A dry run skips script steps, so it never takes these paths; the fixture tests and static validation cover them. A run with `dry_run` set reads a PR without a record as prepared at its head, so it reaches `squash-merge`'s dry run.

## One fix after a failed verification

When `verify-acceptance` fails, the run makes one fix attempt before it stops (template 1.13.0, #3876). The `auto_fix` input turns it off (default `"true"`). It takes the place of a person fixing a small failure and starting a new run.

1. `post-verification` posts the failed report, with the line "The run tries one fix; a second report follows.", and emits `try_fix` and `first_verification`: the failed criteria and checks with their evidence (each cut to about 1,500 characters) and the smaller defects the verifier listed. The verifier lists those defects in its optional `defects` field, problems that fail no criterion, and the report shows them under "Other defects".
2. `fix-failed-verification` runs:
   - The `fix-acceptance` agent (Sonnet), separate from the verifier, reads the report, the diff, the issue and the recipe. It fixes the failed criteria and checks, and a listed defect when it is clearly in the PR's scope, and commits. Or it declines and commits nothing, with a reason: `needs_person`, `decision` (the fix means choosing a behaviour), `not_in_pr` (a test that fails at random, the base, the environment) or `unclear`. One failure like that is enough to decline.
   - `check-acceptance-fix` (`acceptance-fix.sh`, `STAGE=check`) stops the run when the agent declined, and when the fix is unsafe (below). Before it stops it puts the checkout back on the PR head, so nothing is pushed and a retry starts clean. One decline asks a person instead of stopping: see [A criterion the fix can't prove](#a-criterion-the-fix-cant-prove).
   - `verify` builds and tests the fix, with its own `fix-verify` attempts.
   - `push-acceptance-fix` (`STAGE=push`) checks every new commit again, including those `fix-verify` made, refuses when the PR head moved meanwhile, pushes, and posts a "Fix after a failed verification" comment listing each fix and each changed test with the reason its assumption was wrong.
   - `review-pr` reviews only the new commits (`scope=incremental`).
3. `wait-for-fix-checks` waits for the required checks, and `recheck-after-fix` runs `check-pr-ready` with `AUTO_REREVIEW=false`: a blocking finding on the fix refuses, as for any commit after a review. With `DEFER_BASE=true` a base that moved meanwhile is left to `sync-base`.
4. `reverify-acceptance-fix` runs `verify-acceptance` again on the new head. It gets the first report and checks the failed criteria first, but its verdict covers every criterion and every check the recipe requires. `post-fixed-verification` posts the second report. When it passes, the run goes on as usual (the Summary, the gate, `sync-base`, the merge); `merge-gate` reads the last report.

Limits:

- **One attempt per run.** A second failure stops the run with `verification failed after one fix attempt`, and both reports stay on the PR. In the queue the item then parks like any stopped run.
- **The verifier never edits anything,** and the fixing agent can't change the verdict, the criteria or the recipe: a fix that touches anything under `.conductor/` or `.github/` (the recipe and `verify.toml`, the review pipeline, CI, and the scripts, workflows and briefs that verify and merge) refuses, so those need a person. The refusals say `a person must fix it`, never `a person must approve`, because a sign-off can't help a fix that was never pushed.
- **No fix by weakening a test.** The agent changes a test only when the test's own assumption is wrong, and says why in the commit body; the PR comment lists it, and the review of the new commits checks it.
- **Stops without pushing** when the verification was incomplete (no fix is tried), when the agent declines (except the lone `unclear` below, which asks a person), and when the fix is unsafe (also a merge commit or uncommitted changes).
- **`verify` still failing after the fix** fails the run, as `verify` does everywhere, and the fix commits stay local and unpushed. Finish them, push them and start a new run, which reviews the new commits, or drop them (`git reset --hard <PR head>`): until then a new run refuses with "the local branch is not the PR head".
- **Not after the gate.** `merge-prepared` makes no fix: a failure after the base moved is `prepare_again` (see [When the base moved while the gate waited](#when-the-base-moved-while-the-gate-waited)).
- **Accepted findings don't help:** the incremental review carries a review's accepted findings over as blocking, so after a review whose findings a person accepted, `recheck-after-fix` refuses.
- **Cost:** one agent run (Sonnet), `verify`, an incremental review and a second `verify-acceptance`, which costs about as much as a new run's. It saves the wait for a person and a new start.

With `auto_fix=false`, `post-verification` refuses a failed verification as before. A copy of the workflow without the input behaves the same, because an unfilled `AUTO_FIX` counts as off. A workflow dry run skips script steps, so `post-verification` neither refuses nor sets `try_fix`; the block is covered by the fixture tests and static validation, and the two child workflows' smokes are skipped for their required inputs.

### A criterion the fix can't prove

Some criteria can't be settled either way by an agent: "find out why test X fails, or say so if it doesn't reproduce", when the failure doesn't reproduce. `verify-acceptance` marks it `fail`, and the fix agent has nothing to fix. Since template 1.15.0 (#4171) the run asks a person at the gate instead of stopping, when all of these hold:

- the fix agent declined with reason `unclear`;
- the report has exactly one failed criterion;
- no check failed or was incomplete, and it isn't a [path-triggered suite](#path-triggered-suites-after-a-base-merge) failure.

Then `check-acceptance-fix` puts the checkout back on the PR head and emits `accept_unverified`. Nothing is pushed, and the run skips `verify`, `push-acceptance-fix`, the incremental `review-pr`, `wait-for-fix-checks`, `recheck-after-fix` and `reverify-acceptance-fix`: there is no new commit to build, review or verify. `merge-gate` reads the whole report again and accepts it only in that shape, with the `check-acceptance-fix` entry after the last `verify-acceptance`. Anything else fails the run, as an unreadable report does.

**The gate.** The `human_review` prompt shows the criterion, the verifier's evidence and the fix agent's reason, in the same prompt as any `needs_person` criteria and a sign-off, so a person answers once.

- **Approve** accepts the criterion unverified. The approval comment on the PR names it and the head it was accepted for ("Accepted unverified at `<sha>`"), and it is posted before the merge: a comment that can't be posted fails the run. Then `sync-base` runs and the PR is squash-merged.
- **Reject** stops the run with the note, as any rejection at the gate does.

**After the base moved,** `record-prepared` keeps the accepted criterion in the evidence, and `merge-prepared` doesn't verify the criteria again, so it is not asked again. A conflicting base sends the PR back to be prepared, which verifies and asks again (before 2.0.0, `reverify-resolved-base` carried the accepted criterion over).

**What still stops.** The other decline reasons (`needs_person`, `decision`, `not_in_pr`), and `unclear` with more than one failed criterion or with any failed or incomplete check. The stop reason repeats the agent's summary, which says what is unknown and what would settle it: reproducing the failure, or changing the criterion on the issue. Only the plan gate writes a PR's `## Decisions` section, so editing it by hand doesn't defer a criterion.

**Fails closed.** A copy whose `fix-failed-verification` passes no `FIRST_VERIFICATION` refuses every declined fix as before. One with the new child but an older `verify-and-merge` goes on to `reverify-acceptance-fix`, whose second failure refuses.

## The Summary

The squash commit's body comes from the PR's `## Summary`, which `pr-body.sh` writes when the PR opens. Review rounds and hand fixes can change the code afterwards (#3471), so the run refreshes it before the merge, after `post-verification` and before the `human_review` gate, so whoever approves sees the final text.

`push-and-pr.sh` ends the body with a hidden `<!-- conductor-summary-head: SHA -->` comment, the head the Summary was written for. `check-summary` reads it:

- marker equals the head: `summary_current`, so the run goes straight to the merge with no model call
- marker is an ancestor and only merge commits followed (a base merge): `summary_current`
- a non-merge commit followed, or the marker is not an ancestor (rebased, force-pushed): `summary_stale`
- no marker (a hand-opened or `--fill` PR, or one from before this): `summary_stale` when a non-merge commit on `origin/<base>..HEAD` is dated after the PR's `createdAt`
- no `## Summary` section: `summary_current`; `squash-merge` uses the first paragraph as before

`update-pr-summary` moves the marker to the head even when the Summary was still accurate, so a re-run at the same head skips the agent. `squash-merge` re-reads the body and strips HTML comments, so the commit and the PR agree and the marker never reaches a commit.

## Refusals

A refusal leaves the PR open on purpose, so it is recorded as **stopped**, not failed (#3611, #3747). The scripts exit non-zero with `FLOW_STOP: not merged: <reason>` as their last stderr line (the `refuse` helper), so the step and the run end with status `stopped` and the reason `not merged: <reason>`: `outcome: stopped` and `stop_reason` in `conductor workflow wait --json` (exit code 1) and the MCP wait, list and get tools, an amber "stopped" badge in the TUI and web run lists, and a "Workflow Stopped" notification (`workflow_run.stopped`). A stopped run is not counted as a failure, is never retried or auto-resumed, and resumes like a failed one: resume runs the refusing step again. Rejecting the `human_review` gate is such a refusal too: `record-rejection` stops the run with `not merged: rejected at human_review: <note>`. (Before template 1.8.0 the run's stored status was `failed`.) A conductor older than 0.28.0 doesn't know `FLOW_STOP:` and shows these refusals as plain failures, and a repo pinned to a pipeline base older than 0.28.0 still writes the legacy `conductor-stop:` line, which conductor shows as stopped on a `failed` run. A real error stays **failed**: a gh or git call that could not read, fetch or post, an invalid input, a `.conductor/verify-recipe.md` that neither the branch nor its base has, an unreadable verification report, a failed push or merge, a script crash and a usage-limit failure. Those scripts use the `fail` helper, which writes no marker. The marker must stay the last stderr line, so nothing may print after `refuse`.

Each refusal is one line, which becomes the step error:

- no open PR for the branch, or the PR is a draft
- a `release/*` PR into the default branch (those are rebase-merged by hand, then `scripts/release/finish.sh`)
- no `.conductor/verify-recipe.md` on the branch or its base (a failure, not a stop). When the base gained it after the branch forked, the base is merged in as for any branch behind its base; a dry run, which doesn't merge, refuses and says to update the branch first (#3780). A branch that deleted the recipe itself still fails
- the local branch is not the PR head
- no conductor review by a trusted author (OWNER, MEMBER, COLLABORATOR, or a bot login listed in `TRUSTED_REVIEW_BOTS`, which conductor-ai sets to `conductor-ai-reviewer[bot]`; not dismissed; the rule lives in `lib-trusted-review.sh`), or the latest one predates the head commit (with `auto_rereview=false`, or when it is not an ancestor of the head: a rebased or force-pushed branch; a review whose findings a person accepted follows the next item instead), or it is not All Clear and a person didn't accept its findings (see [Accepted findings](#accepted-findings)); the refusal says why no acceptance counts and lists up to three blocking findings as `reviewer file:line`. With `auto_rereview=true` a review with blocking findings followed by commits of the PR's own is re-reviewed instead (see [A fix after blocking findings](#a-fix-after-blocking-findings)); it still refuses with no new commits, only merges of the base, an incomplete review, or blocking findings with no file or no readable data. A review on the head blocked only by sign-off findings (removed or flipped tests) that a person answered on the PR is re-reviewed instead (see [A sign-off finding a person answered](#a-sign-off-finding-a-person-answered)); a reply from a bot or an agent, or one naming another file, doesn't count. The verdict comes from the review's data payload, or from the first line of the body when the review has none (#3835)
- the review's findings were accepted, and the head has changes since then that are not a plain merge of the base: run `iterate-pr`
- the review was posted as a comment because the PR changes the review pipeline, and nobody approved it (approve the PR, or run with `confirm=true`, `ask_sign_off=true` or `sign_off=true`). The refusal reads `review pipeline changed; a person must approve, or re-run with confirm=true`; the queue runner holds an item for a sign-off on the phrase `a person must approve`, and `test-verify-and-merge.sh` fails if the script stops saying it
- at `recheck-after-conflicts`, a withheld review that the answer at the gate doesn't cover: `the merge of <base> (<sha>) changed review-pipeline files by hand (<files>)`, commits other than base merges, or a gate that didn't ask about it. At `squash-merge`, a withheld review with no recorded sign-off. Run verify-and-merge again to be asked (#3846)
- a required check failing, or still running with `wait_for_checks=false` (or at a recheck)
- at `squash-merge`, a required check on the head failing (`required check failing on <sha>: <names>`) or still running (`required checks not green on <sha>: <names>; resume after CI passes`): checks that registered after `check-pr-ready` read them. Resume the run once CI passes
- merge conflicts, with `auto_rereview=false`, in a dry run, or when a person accepted the review's findings (that refusal adds `the accepted findings don't cover a conflict resolved by an agent, run iterate-pr`). Otherwise the run resolves them (see [A conflict at the start](#a-conflict-at-the-start)); GitHub reporting a conflict on a branch that already contains its base still refuses
- at `stop-prepare-again`, `<base> moved and conflicts with the branch in: …`, `<base> moved and the merged head fails: …`, `PR #N has commits that weren't prepared, or was rebased` or `PR #N has no record of being prepared for merge`, each ending `run verify-and-merge again to prepare it again` (`merge-prepared`'s `prepare_again`, since 2.0.0). `sync-base` still refuses uncommitted changes in the worktree
- at `push-base-merge`, a base merge whose conflicts weren't resolved, that left conflict markers, or that isn't exactly one merge commit: merge the base by hand and run verify-and-merge again. For a conflict at the start the reason names the conflicting files (`(conflicts in: <files>)`), and the checkout is put back on the PR head, so nothing is pushed and a retry starts clean
- at `post-verification`, `verification failed: <summary>`: a criterion or a required check failed, or a required check could not run. With `auto_fix` on, a failed criterion or check gets one fix first (see [One fix after a failed verification](#one-fix-after-a-failed-verification)); a report with nothing failed, such as a missing recipe, still refuses here
- at `check-acceptance-fix`, `verification failed; the fixing agent made no fix (<reason>): <summary>` (a lone `unclear` asks at the gate instead, see [A criterion the fix can't prove](#a-criterion-the-fix-cant-prove)), or a fix that changes review-pipeline files or the files that verify or merge the PR (`a person must fix it`), includes a merge commit, has no commit or leaves uncommitted changes. Each says `nothing was pushed`. At `push-acceptance-fix`, the same checks over the commits `verify` added, and `PR #N changed while the fix was made`
- at `post-fixed-verification`, `verification failed after one fix attempt: <summary>; both reports are on PR #N, left open`
- at `post-verification`, `post-fixed-verification` or `post-resolved-verification`, `a path-triggered suite failed on <sha> after the base merge[ after one fix attempt]: <check> (failing tests: …); the acceptance criteria weren't checked` (see [Path-triggered suites after a base merge](#path-triggered-suites-after-a-base-merge)). After the gate a suite failure is `prepare_again` with `failed_after_base` (since 2.0.0).
- at `post-verification`, `verification incomplete: <summary>; nothing failed, so a resume or a hand merge is safe once the cut-short check passes` (#3659): a required check was cut short (the agent's command timeout, or the recipe's cap) and nothing failed. The report is headed "Verification incomplete" with verdict `incomplete`. Resume the run, or run the check yourself and merge by hand
- the branch does not contain its base, with `auto_rereview=false`: the base is merged in and pushed, then the run stops so the new head gets reviewed (`iterate-pr`), and you re-run verify-and-merge. With the default, see below; if the base moves again during the re-review, `sync-base` merges it in before the merge

A `dry_run` of the workflow skips every script step (the engine records "dry-run: script not executed", `runkon-flow` `src/executors/script.rs`), so `check-pr-ready`, `post-verification`, `check-summary` and `squash-merge` never run and nothing is posted, merged or pushed. Their `DRY_RUN=true` branches apply only when you run a script by hand, where it prints what it would do.

## Accepted findings

When `iterate-pr` stops at its review stop, a person who approves the `human_approval` gate accepts the blocking findings it showed, at the commit the review was about (#3853). Approving its `human_review` gate, which opens when the re-review after a triage pushback still blocks, does the same (#3865); "review stop" below and in the refusals means either gate. `check-pr-ready` then takes that acceptance in place of the All Clear (template 1.9.0, conductor 0.31.0 or later), and so does the queue when the ticket run ends.

**The proof is the gate's own row in conductor's database.** `check-pr-ready` passes its run ID (`WORKFLOW_RUN_ID`), the PR and the reviewed commit to `conductor pipeline review-acceptance`, which takes the newest review stop for that PR and commit in the run's repo, whatever its answer; it counts only if a person approved it. `record-review-acceptance.sh` also posts the acceptance on the PR (who, which findings, at which commit, with the note), but nothing reads that comment, a review body or an agent's output as proof. A person's reply to a sign-off finding can start a re-review (see [A sign-off finding a person answered](#a-sign-off-finding-a-person-answered)), and the re-review decides.

It counts only when all of these hold:

- the gate was approved by a person, in a run that isn't a dry run; a rejection, a later unanswered or rejected stop, or a resolver doesn't count
- the review was complete: an Incomplete review can't be accepted
- the step that posts it (`record-review-acceptance`, or `record-pushback-acceptance` after the pushback gate) completed, so the acceptance is on the PR; when posting failed, resume the `iterate-pr` run
- every blocking finding of the latest review is one the gate showed (same reviewer, file, line, severity and message). A review too long to carry its data must be the very review the gate was about

**What it covers.** Only the missing All Clear. The sign-off for a review pipeline change, the required checks, conflicts and the acceptance criteria are checked as usual.

**New commits.** It stays valid across a plain merge of the base: one whose result is exactly what git makes of the two parents (this needs git 2.38 or later). A re-review would raise the accepted findings again, so there is none: when `check-pr-ready` merges the base in, or still-running checks are the only blocker, it emits `checks_pending`, and the run waits for the checks and goes on. With `auto_rereview=false` or `wait_for_checks=false` it stops after the merge; re-run it once the checks pass. Before the `human_review` gate, a conflict resolved by hand, or any other commit, ends the acceptance: the run refuses and points to `iterate-pr`. After the gate, `sync-base` treats a conflicting or hand-edited base merge differently: the PR gets a full review, which must be All Clear, and the acceptance no longer counts. A git command that fails during that check, such as `merge-tree` on git before 2.38, fails the step with git's message.

With an older conductor, or without a run ID, nothing is accepted and the review refuses as before.

## Sign-off

A PR that changes the review pipeline was reviewed by its own changes, so its review is posted as a COMMENT: the approval is withheld, and a person has to sign it off. Without one of the inputs below, or a person's approval on GitHub, `check-pr-ready` refuses.

**At the gate: `ask_sign_off`** (default `"false"`, template 1.9.0, #3846). The milestone queue passes `true` to every merge when the workflow declares the input. `check-pr-ready` then lets the withheld review through and emits `review_withheld`, and `merge-gate` asks about it at `human_review`, after `verify-acceptance`, in one prompt with any criterion that needs a person. The prompt links the PR and names the head the answer is for and the changed review-pipeline files (at most 20). When the review couldn't check for pipeline changes, it says that instead.

- **The PR's diff decides too.** Without a GitHub approval or a `sign_off`, a PR that changes review-pipeline files is asked about even when its review has no notice: the changed pipeline wrote that review, a re-review included.
- **The answer covers** that head and later clean merges of the base: `record-prepared` records it as `signed_off_sha`, and `merge-prepared`'s `squash-merge` reads it from the record. Any other new commit, and a base merge with conflicts or hand edits, is `prepare_again` (since 2.0.0), and running verify-and-merge again asks again.
- **New pipeline commits after the last review** don't refuse: they are re-reviewed, and the gate asks about the whole PR.
- **With `confirm=true`** the gate explains a withheld review the same way, and the same rules hold for the answer.
- **Nothing merges without the answer.** `record-approval` emits `signed_off_sha` only when the gate asked about the withheld review, and `squash-merge` refuses a withheld review without it, also when a repo overrides one of the scripts in between.
- **An `ask_sign_off`, `REVIEW_WITHHELD` or `ASKED_SIGN_OFF` with no value** fails the run. One that isn't passed at all counts as `false`, because a base merge can bring newer scripts into a run with an older definition.

**Given elsewhere: `sign_off`.** `sign_off` (default `"false"`, template 1.5.0) is passed to every `check-pr-ready` run as `SIGNED_OFF`. When `true` it lets the withheld-approval COMMENT review through, like `confirm=true`, but it opens no gate: it records a person's say-so that happened elsewhere. The milestone queue sets it after `conductor queue approve <ticket>`, so a person decides about the review once, not again at `human_review`. It bypasses only that one refusal: a stale review, a failing check, a conflict and an unmet acceptance criterion still refuse, and a criterion that needs a person still opens the gate, because the sign-off says nothing about it. `check-pr-ready` refuses when `SIGNED_OFF` is not `true` or `false`. It does not cover commits made after the review that touch review-pipeline files (see "After commits since the last review"). Only a repo without `ask_sign_off` still needs it: [queue.md](../queue.md#sign-off) says when it can be removed.

## Waiting for CI

A ticket-to-pr run ends before CI does, so an approved head often has required checks still running. With `wait_for_checks` (default `true`), when that is the only blocker `check-pr-ready` emits `checks_pending` instead of refusing (#3480). `wait-for-pending-checks` then polls the required checks (30 s, 45 minutes), and `recheck-after-checks` runs the readiness checks once more with `AUTO_REREVIEW=false` and `WAIT_FOR_CHECKS=false`: no second wait, no auto re-review, so a push, a base move or a new review during the wait refuses. A failing check, a stale review, unreviewed commits and conflicts refuse straight away, as before. A head behind its base takes the base-merge path below instead, because the merge replaces the head the pending CI belongs to. `wait_for_checks=false` keeps the old refusal. A dry run skips scripts, so the smoke takes the direct path.

**The wait comes after the acceptance check (#4187).** Since template 1.15.0 the `if check-pr-ready.checks_pending` block sits after `verify-acceptance` and before `post-verification`, not before `merged-suites`. Merges into one base run one at a time, so each merge's length is the queue's merge throughput, and the acceptance check reads the PR, the issue and the diff at the head without needing CI's result. GitHub runs CI on its own, so the agent and CI now overlap instead of following each other. What still holds:

- A check that fails while waiting stops the run at `wait-for-pending-checks`, naming the check, before `post-verification` posts or uses the report. The PR doesn't merge. The acceptance agent may already have run by then: a wasted agent run when an approved PR fails CI, a trade-off accepted because that is rare here.
- A push, a new review or a base move during the wait (or during the agent's run) refuses at `recheck-after-checks`, so the report for the old head is never posted or used. `post-verification` also refuses when the local head isn't `head_sha`.
- `post-verification` takes the report from `prior_contexts`, the last `verify-acceptance` entry, as `merge-gate` does, because `prior_output` is then the recheck's output. The child workflows (`reverify-acceptance-fix`, `reverify-resolved-base`) have no wait between their `verify-acceptance` and their post step, so they still read `prior_output`.

The step start times show the overlap only in a real run: a dry run skips scripts, so `.conductor/tests/test-verify-and-merge.sh` checks the order in the workflow and the template instead.

## Repos whose PRs run no CI

When no checks are reported, `check-pr-ready` and `wait-for-pr-checks` can't tell a repo without CI from a push whose checks haven't registered yet, so they wait (about 2 and 5 minutes). A repo whose PRs run no CI turns those waits off in `.conductor/pipeline.toml` (#3812):

```toml
[ci]
pr_checks = false   # default: true
```

- Both scripts read it from `origin/<the PR's base branch>` only, so a PR can't change it for its own merge, and the PR that adds it still waits.
- It only skips the wait for checks to appear. A check that is reported, or was named before a base merge, still counts: a failing one refuses, and a running one refuses or is waited for, as without the setting.
- The warning that no checks were reported stays, here and in `squash-merge`.
- A failed fetch or a value other than `true` or `false` prints a note and keeps the wait.

Remove the setting when the repo adds CI: with it, a PR can merge before its checks register. [pipeline/README.md](../../pipeline/README.md#prs-that-run-no-ci) has the version it needs.

## After a base merge

When the branch doesn't contain its base, `check-pr-ready` merges the base in and pushes. That is checked last, so it happens only when every other check passed. With `auto_rereview` (default `true`) it then emits `base_merged` and the run continues instead of stopping:

1. `iterate-pr` runs on the new head. The re-review is incremental since the last trusted review (#3421).
2. `wait-for-pr-checks` polls `gh pr checks --required` every 30 s, up to 45 minutes (`WAIT_TIMEOUT`, `POLL_INTERVAL`). It waits for the PR head to match the local head and for every required check named before the merge to be present and passing.
3. `recheck-pr-ready` runs the readiness checks once more, with no further auto re-review.
4. Verification and the merge go on as usual.

**A head an earlier run moved.** If a previous run (or a person) already merged the base and pushed, nothing has reviewed that head, so the review predates it, and CI on the merge commit may still be running. With `auto_rereview=true`, `check-pr-ready` treats such a head like a base merge made in this run when every commit since the last trusted review is a merge whose other parents are on `origin/<base>`: the stale review and still-running required checks don't refuse, and it emits `base_merged` for the current head (#3452). The review must still have been All Clear on its own commit, and a failing check still refuses. (A review whose findings a person accepted gets no re-review here, see [Accepted findings](#accepted-findings).) Any other commit since the review takes the path in "After commits since the last review" below, and for an All Clear review `auto_rereview=false` keeps both refusals ("predates head"). An accepted review passes across plain merges of the base whatever `auto_rereview` is.

The run stops with a one-line reason, leaving the PR unmerged, when `iterate-pr` fails or hits max iterations, a required check fails, the wait times out, or the re-check refuses (the review is not All Clear, the head doesn't match). Only one automatic round happens. If `iterate-pr` reaches its human gate (a pushback it can't resolve, a finding that repeats after triage, or its `max_review_rounds` cap with blocking findings left, #3721), the run pauses there. A run that hits a base move costs a review (about $2-2.50) and up to 45 minutes of waiting.

A workflow dry run skips script steps, so `base_merged` is never set and the smoke run takes the direct path. The re-review block is covered by static validation and `iterate-pr`'s own smoke.

### Path-triggered suites after a base merge

A merge of the base can bring in a test from another PR that fails against this one, with neither PR wrong on its own. The review of the merged head finds nothing to fix, so `verify` doesn't run, and the failure used to surface only in `verify-acceptance`, 10 minutes into the run. Since template 1.14.0 (#3980) `merged-suites` runs the repo's `[[test_when]]` suites ([pipeline README](../../pipeline/README.md#after-a-base-merge)) on the merged head before the criteria are checked:

- **Which suites.** Those whose `paths` the PR's own diff touches, or the changes since the head before the merge (`merged_from`: the head before the branch's first merge of the base). `check-pr-ready` reads it from the branch's history, not from what the run did, so a new run after a suite failure or a stop still runs the suites. A branch that holds a base merge therefore runs its matching suites on every `verify-and-merge` run.
- **A failure** skips `verify-acceptance`. `post-verification` posts the failure as a failed verification with the failing tests, and with `auto_fix` on the run makes its one fix attempt ("One fix after a failed verification"); `reverify-acceptance-fix` runs the suites again on the fixed head first. With `auto_fix` off, or after the attempt, the run stops: `a path-triggered suite failed on <sha> after the base merge: <check> (failing tests: …)`.
- **A pass** goes to `verify-acceptance` as `suites_passed` and `suites_head`. On that head the brief records each suite as a passed check and doesn't run it again; on any other head it runs the recipe's checks as usual.
- **After the gate,** `merge-prepared`'s clean merge runs the suites again as `merged-base-suites` (with `synced_from`, the prepared head), then `verify` and the CI wait, before the squash-merge. A failure is `prepare_again` with `failed_after_base` and the failing checks: there is no fix attempt in the merge, and a new run prepares the PR again with its fix.
- The steps have a 5400-second timeout; a step that times out fails the run. A dry run, a branch with no base merge, a repo without `.conductor/verify.toml` and a repo with no `[[test_when]]` entry run no suite. A repo with entries needs conductor 0.33.3 or later: an older one rejects `verify.toml`, so `merged-suites` fails the run ("could not decide which suites to run"). Upgrade conductor.

## A conflict at the start

When the branch conflicts with its base as the run starts, `check-pr-ready` doesn't refuse with `auto_rereview` on (template 1.11.0, #3869). The same holds when GitHub reports the conflict (`mergeable` is `CONFLICTING`, step 6) and when only the local merge finds it (step 7): GitHub's report only hands the decision to the local merge. A merge that turns out clean takes the base-merge path above, and a branch that already contains its base still refuses. On a real conflict `check-pr-ready` aborts its trial merge, commits and pushes nothing, and emits `base_conflicts` with `head_sha` (the PR head) and `conflict_files` (at most 20, comma-separated). Every earlier refusal still comes first: no or a blocking review, a withheld review nobody may sign off, a failing check. A stale review and still-running checks don't refuse, because what follows covers them.

1. `resolve-base-conflict` runs the `resolve-base-merge` agent, which merges `origin/<base>` into the head and resolves the conflicts in one merge commit, then `push-base-merge`, which checks that commit and pushes it, then `review-pr` with `check-pr-ready`'s `rereview_scope` and `rereview_since` (#4211):
   - **`resolution`** (the default) reviews the commits since `rereview_since` in the PR's files only. `rereview_since` is the latest conductor review's commit (so a follow-up fix made after a stale review is reviewed too), or the PR head before the merge when that review isn't in its history. The files are the PR's files now and at that commit, and any file a merge changed by hand, kept where they changed: the resolved conflicts and the PR files the base also changed are reviewed, a PR file the base didn't touch is not reopened, and files only the base changed are left out. When that can't be worked out, it reviews the whole PR.
   - **`full`** reviews the whole PR, as before. A repo sets it with `[review] rereview_after_conflict = "full"` in `.conductor/pipeline.toml` ([pipeline README](../../pipeline/README.md#re-review-after-a-conflict)); an unknown value fails `check-pr-ready` with an error naming the key. The re-review after [a sign-off finding a person answered](#a-sign-off-finding-a-person-answered) is always full.

   When that review has a blocking finding, `prepare-merge` calls `iterate-pr` once (`skip_start_hook = "true"`) right after `resolve-base-conflict`: it reuses the review just posted, fixes the findings and reviews the fix. A finding on code the PR itself added is fixed without a person. The resolution is a workflow of its own so that no step name repeats when the base conflicts again at `sync-base`; the `iterate-pr` call sits in `prepare-merge` because under `resolve-base-conflict` it would pass the workflow depth limit of 5.
2. `wait-for-start-conflict-checks` waits for the required checks on the new head (the resolution, or the fix round's last push).
3. `recheck-after-start-conflicts` runs `check-pr-ready` with `AUTO_REREVIEW=false`, `SIGNED_OFF=false`, `DEFER_BASE=true`, `POST_CONFLICT=true` and no `WORKFLOW_RUN_ID`.
4. `verify-acceptance`, the gate, `record-prepared` and `merge-prepared` run as usual, on the resolved head.

- **One round.** A base that moves or conflicts again during the review is left to `merge-prepared` (`DEFER_BASE`), which handles it as in [When the base moved while the gate waited](#when-the-base-moved-while-the-gate-waited).
- **A person's approval still counts as before, and covers only what they saw.** A `sign_off` from `conductor queue approve` was given before the agent's resolution, so the recheck runs without it: a withheld review is asked about at the `human_review` gate with `ask_sign_off` (as the queue runs it), and otherwise refuses with `a person must approve`, which the queue parks for `queue approve`. Accepted findings don't cover the resolution either: the review on the new head must be All Clear, and a finding accepted at the fix round's review stop still refuses at the recheck. A PR whose findings were accepted refuses on a conflict up front and points to `iterate-pr`, because the re-review would raise them again. A person's GitHub approval given before the resolution still counts when the repo doesn't dismiss stale approvals, as on the `sync-base` path.
- **Refusals.** When the agent can't resolve the conflict, or leaves conflict markers or a commit that isn't one merge of the base, `push-base-merge` refuses with the conflicting files in the reason, pushes nothing and resets the checkout to the PR head, so a `conductor queue retry` starts clean. A blocking finding left after the fix round refuses at the recheck (so does one when the round stops at its round cap or a gate, or fails), and a failing check at the wait or the recheck.
- **Unchanged:** `auto_rereview=false` keeps the `merge conflicts` and `branch conflicts` refusals, and so does a dry run.
- **Cost:** one agent run (Sonnet) and one review, of the resolution and the PR files the base changed by default (a full review with `full`), plus an `iterate-pr` round when that review blocks. GitHub runs no PR checks while a branch conflicts, so `check-pr-ready` may first spend its short wait for checks to register; the push of the merge starts them.

A workflow dry run skips script steps, so `base_conflicts` is never set; the block is covered by the fixture tests and static validation.

## After commits since the last review

After a follow-up fix (a CI fix, a flake fix), the last conductor review predates the head. With `auto_rereview=true` (template 1.6.0, #3610), when that review's commit is still an ancestor of the head and the commits since it are not only merges of the base, `check-pr-ready` emits `needs_rereview` with `rereview_since` set to the reviewed commit, and the run continues:

1. `review-pr` runs with `scope=incremental` (`rereview_scope`) and `since=<rereview_since>`: a review of just those commits. There is no triage and no fixing here; `iterate-pr` stays the tool for that.
2. `wait-for-rereview-checks` polls the required checks on the head.
3. `recheck-after-rereview` runs `check-pr-ready` with `AUTO_REREVIEW=false` and `WAIT_FOR_CHECKS=false`: the new review must be All Clear on the head. Only one automatic round happens.

Still refused, with the reason on stderr: a blocking finding in the re-review, a failing required check, a rebased or force-pushed head (the last review is not an ancestor: "not an ancestor"), an old review with blocking findings that a re-review can't check (below), accepted findings (they don't cover new commits, see [Accepted findings](#accepted-findings)), and a head that moves during the wait. A branch behind its base takes the base-merge path first (its `iterate-pr` review covers the extra commits too). `auto_rereview=false` keeps the "predates head" refusal.

**Sign-off.** A `sign_off=true` was given for the PR as reviewed, so it does not cover new commits that touch review-pipeline files (the list in `lib-review-pipeline.sh`, shared with `submit-review.sh`'s self-review notice; it includes `.conductor/pipeline.toml`, because the pin picks the reviewers). `check-pr-ready` refuses before spending the re-review: "review pipeline changed in commits after the last review (<files>); a person must approve, or re-run with confirm=true". `confirm=true` or a person's GitHub approval lifts it. With `ask_sign_off=true` and no `sign_off`, the run goes on and asks at the gate. With both, it refuses without that phrase ("..., which the sign-off doesn't cover; run verify-and-merge again to be asked"), so the queue item fails and its retry asks at the gate. New commits that don't touch those files keep the sign-off.

A re-review costs about as much as one incremental review. A workflow dry run skips script steps, so `needs_rereview` is never set and the smoke takes the direct path; the block is covered by static validation and `review-pr`'s own smoke.

### A fix after blocking findings

Since template 1.12.0 (#3870) the same path runs when the last review had blocking findings and commits of the PR's own follow it: a retry after a fix starts the review itself, so nobody has to run `review-pr` by hand first. The `needs_rereview` context says the earlier review had blocking findings. The incremental `review-pr` decides whether each of them is fixed: `fetch-previous-round` loads them, `review-reply-check` reads the new commits against each, and `aggregate-reviews` carries each one over as blocking unless it is fixed (with a changed file as evidence) or answered ([#3587](https://github.com/devinrosen/conductor-ai/issues/3587)). A finding that is still open keeps the new review from being All Clear even when the new commits have no findings of their own, and `recheck-after-rereview` then refuses. Only one automatic round happens; that refusal lists up to three blocking findings of the new review as `reviewer file:line` (never their text, so a message can't read as "a person must approve" to the queue).

It still refuses as before, without a review:

- no commits since the review, or only merges of the base: nothing has answered the findings (except [a sign-off finding a person answered](#a-sign-off-finding-a-person-answered));
- `auto_rereview=false` ("predates head");
- an incomplete review ("is incomplete");
- a blocking finding with no file, such as a reviewer that returned no output, or a review whose data payload can't be read or lists no blocking findings: the carry-over can't check those, so re-run `review-pr`.

Findings a person accepted keep their own rule (see [Accepted findings](#accepted-findings)), new commits that touch review-pipeline files still need a person (see "Sign-off" above), and a branch behind its base still takes the base-merge path first: `iterate-pr` reviews the new head with the same carry-over.

### A sign-off finding a person answered

A sign-off finding (a removed or flipped test, #3986) says a person can clear it by replying on the PR naming the test file. That reply is read by the next review, and a PR with no new commits gets none, so before #4141 a queued merge kept refusing until someone ran `review-pr` by hand. Now, with `auto_rereview=true` and outside a dry run, `check-pr-ready` emits `needs_rereview` when all of these hold:

- the last trusted review is on the PR head itself;
- it isn't All Clear, nobody accepted its findings, and every blocking finding is a sign-off finding with a file;
- a person replied on the PR after that review, naming each finding's file.

The replies are the ones `fetch-pr-replies.sh` gives the next review. A reply counts only from an OWNER, MEMBER or COLLABORATOR that isn't a bot (`author_type` `Bot`, or a login ending in `[bot]`), and not when it is an agent's `[Pushback on`/`[Clarify on` comment or one of conductor's own posts (a `<!-- conductor-` marker). It names a file when it is an inline comment on that path, or its body holds the full path or the file's basename as a whole token: the review aggregator's rule. Several replies may name the files between them.

`check-pr-ready` sets `rereview_scope` to `full` and leaves `rereview_since` empty, so `review-pr` reviews the whole PR, whether or not it has a `resolve-scope` step. The order inside that review is the same as in a hand-started `review-pr`. The reviewers run before `fetch-pr-replies`, so Test Coverage judges the removed tests again from the diff, the PR description and the ticket, not from the reply, and without a citation it raises the sign-off finding again. `review-reply-check` then reads the person's reply. When it judges that the reply answers the finding (it is about the same file and says why no change is needed), the aggregator moves the finding to "Previously answered", so it no longer blocks. A reply that only names the file may not be judged an answer. If the replies can't be read, the merge refuses as for no reply, and the step's stderr says why. The reply is never the proof: `recheck-after-rereview` runs with `AUTO_REREVIEW=false` and needs an All Clear review on the head, and the reply then predates the newest review, so there is one round only. Still-running required checks don't refuse; `wait-for-rereview-checks` waits for them after the review. A review with any other blocking finding refuses as before, listing them, and so does one whose head has moved on (new commits take the path above, base merges refuse).

**Clearing a sign-off finding on a queued PR.** Any of these:

- reply on the PR naming each test file and saying why the test goes, then retry the merge: `conductor queue retry <ticket>` (action `merge_again`). The run re-reviews the whole PR and merges once that review is All Clear;
- cite the decision in the PR description and re-run `review-pr`, then retry the merge;
- approve at `iterate-pr`'s review gate, which accepts the findings (see [Accepted findings](#accepted-findings)).

The full review costs about as much as a hand-started `review-pr`, and like one it can raise new findings, which the recheck then refuses.

## The recipe

`.conductor/verify-recipe.md` is the repo's own instructions to `verify-acceptance`: how to build the branch, how to exercise each kind of change (CLI, API, UI), what never to touch (production data, real config homes, a migrated database), which pipeline checks to run for changed scripts or workflows, and what a correct release-branch target is. conductor-ai's is the reference. The agent's Bash tool stops a command after 10 minutes, so the recipe names the checks that can outlive that (conductor-ai's `.conductor/tests/run.sh`), and the brief runs those detached with output in a file under `$TMPDIR` and polls it until the check ends; one still cut short is recorded as `incomplete`. Without it the run fails before any agent call. A PR opened before the repo adopted the recipe gets it from the base merge (#3780).

**Checks that come from CI (#3684).** The recipe says which results the agent takes from CI instead of running them. The required checks (conductor-ai's Format, Clippy, Test and Validate Workflows) are confirmed passing or still running on the head by `check-pr-ready`, and the run waits for any still running after the agent, before `post-verification` (#4187), so the recipe doesn't repeat them. A check that isn't required is read with `ci-check-result.sh <sha> <check name> [<step name>]`: it takes the newest check run of that name on the commit and prints `result=pass|fail|skipped|pending|missing` with the CI job's URL (exit 0 pass, 1 fail, 3 no evidence, 2 error). With a step name it reads that step's conclusion from the job, because a job whose steps are all gated on a path filter still reports `success` when it ran nothing; conductor-ai's Pipeline Scripts job is one, so its recipe names the `Run pipeline script tests` step. The agent records a CI result as a check with a `link`, which the report renders as a "CI run" anchor (only a plain `https://` URL is rendered). A pass means no full local `.conductor/tests/run.sh`; a fail is a `fail`, never outvoted by a local run; pending means CI is still running on this head, often because the agent now runs alongside it: the agent runs the targeted fixtures first, then polls the check for about 30 minutes, and falls back to the full local run only if it is still pending; skipped or missing falls back to the full local run at once, detached as before, with the reason in the excerpt. The fixture files that cover the issue's criteria and the changed scripts always run locally. CI runs a `pull_request` job on the PR's merge ref but attaches the check run to the head SHA, the same trust `check-pr-ready` gives the required checks.

## What it does not do

It does not delete the worktree or branch, because the run executes in that worktree. `squash-merge` prints the cleanup command (`conductor worktree cleanup`). A `release/*` → `main` PR stays manual.

## Adopting it in another repo

1. `conductor_instantiate_template` `verify-and-merge`, `prepare-merge` and `merge-prepared` into the repo. A copy of verify-and-merge older than 2.0.0 keeps working as one workflow; to take the two parts, instantiate all three together.
2. Copy `check-pr-ready.sh`, `post-verification.sh`, `check-summary.sh`, `update-pr-summary.sh`, `merge-gate.sh`, `record-gate-answer.sh`, `record-prepared.sh`, `read-prepared.sh`, `sync-base.sh`, `prepared-outcome.sh`, `post-prepared.sh`, `stop-prepare-again.sh`, `merged-suites.sh`, `verify.sh`, `push-base-merge.sh`, `acceptance-fix.sh`, `squash-merge.sh`, `lib-dirty-tree.sh`, `lib-check-text.sh`, `lib-base-merge.sh`, `lib-criteria.sh`, `lib-findings.sh`, `lib-gh-retry.sh`, `wait-for-pr-checks.sh`, `lib-git-retry.sh`, `lib-pr-checks.sh`, `lib-review-pipeline.sh`, `lib-trusted-review.sh`, `lib-path.sh`, `lib-review-delivery.sh` and `lib-pipeline-conductor.sh` from conductor-ai's `.conductor/scripts/` (and `ci-check-result.sh` when the repo's recipe reads a check from CI), plus `.conductor/agents/verify-acceptance.md`, `.conductor/agents/refresh-summary.md`, `.conductor/agents/resolve-base-merge.md`, `.conductor/agents/fix-acceptance.md`, `.conductor/schemas/verify-acceptance.yaml`, `.conductor/schemas/refresh-summary.yaml` and `.conductor/schemas/fix-acceptance.yaml`. For the marker, take the summary-head lines of `push-and-pr.sh` too; without it `check-summary` uses the `createdAt` fallback.
3. To be asked for a sign-off at the gate, a copy instantiated before template 1.9.0 needs the `ask_sign_off` input, every `env` value that goes with it (the template's "Sign-off at the gate" hint lists them) and the current scripts. Add the input last: without it the queue keeps using `conductor queue approve`.
4. `conductor queue approve` needs the `sign_off` input: a copy instantiated before template 1.5.0 has none, and `conductor queue approve` refuses for that repo until the workflow is updated (add the input and `SIGNED_OFF = "{{sign_off}}"` to the env of each `check-pr-ready` script, and copy the current `check-pr-ready.sh`). A copy whose refusal doesn't contain `a person must approve` still works, but its COMMENT reviews park the queue item as a plain refusal.
5. `wait-for-pr-checks.sh` is needed even without `iterate-pr`: the `if check-pr-ready.checks_pending` block uses it too. A copy instantiated before template 1.15.0 waits for pending checks before `merged-suites`; to take the [new order](#waiting-for-ci), move that block to between the `unless merged-suites.suites_failed` block and `post-verification`, add `PRIOR_CONTEXTS = "{{prior_contexts}}"` to `post-verification`'s env, and copy the current `post-verification.sh` with it. Moving the block without `PRIOR_CONTEXTS` makes `post-verification` read the recheck's output as the report and fail. The base-merge path calls the `iterate-pr` workflow (the `iterate-pr` template). Without one, drop the `if check-pr-ready.base_merged` block and set the `auto_rereview` default to `"false"`. The new-commit path calls the `review-pr` workflow directly (the `review-pr` template): without one, drop the `if check-pr-ready.needs_rereview` and `if check-pr-ready.base_conflicts` blocks of `prepare-merge` too; set the `auto_rereview` default to `"false"` as well, because nothing would resolve a conflict at the start. With `review-pr`, copy `resolve-base-conflict.wf` too (since template 1.2.0 it takes `rereview_scope` and `rereview_since`; `prepare-merge` calls `iterate-pr` for the fix round: without `iterate-pr`, drop its `if review-aggregator.has_blocking_findings` block; a copy of `prepare-merge` that passes neither input keeps the full review), and for the [one fix after a failed verification](#one-fix-after-a-failed-verification) `fix-failed-verification.wf` (which also calls the `verify` workflow) and `reverify-acceptance-fix.wf`. Without them, drop the `if post-verification.try_fix` block and set the `auto_fix` default to `"false"`. Keep the names `merge-prepared`, `sync-base` and `prepared-outcome`: the queue lets other merges pass a waiting run only when its workflow calls `merge-prepared` or has the `sync-base` step, and the wrapper stops on `prepared-outcome.prepare_again`. Keep `merge-prepared` free of gates and of calls to other workflows.
6. A copy instantiated before template 1.9.0 needs `WORKFLOW_RUN_ID = "{{workflow_run_id}}"` in the env of each `check-pr-ready` script except `recheck-after-start-conflicts` to take [accepted findings](#accepted-findings), and an `iterate-pr` from the 0.31.0 pipeline base. For the review stop it needs the `review-stop` and `record-review-acceptance` steps. For the pushback gate it needs the `pushback-disputed` step with `PRIOR_CONTEXTS = "{{prior_contexts}}"` in its env, the `human_review` prompt `{{pushback_gate_prompt}}` and, after that gate, the `record-pushback-acceptance` step. Copy the current `review-stop.sh`, `pushback-disputed.sh`, `record-review-acceptance.sh`, `lib-findings.sh` and `lib-pipeline-conductor.sh` with them: without the new script and `PRIOR_CONTEXTS`, an approval of the pushback gate accepts nothing.
7. Write `.conductor/verify-recipe.md`, and adapt the `as` identities and, for issues outside GitHub, the issue closing in `squash-merge.sh`.
8. Smoke it: `conductor workflow validate --dry-run` of `verify-and-merge`, `prepare-merge` and `merge-prepared` from a worktree.

The decision logic of the scripts is covered by `.conductor/tests/test-verify-and-merge.sh`, and `ci-check-result.sh` by `.conductor/tests/test-ci-check-result.sh`.
