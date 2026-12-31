## Diff scope rules

### Working directory — do not `cd`

Run every `git` command from your current working directory. Do **NOT**
`cd` to any other path (including paths you may know from prior sessions
or memory like `/Users/.../Personal/conductor-ai`). The harness has
already placed you in the worktree that holds this PR's branch — any
other checkout will have a different `HEAD`, producing a fabricated
diff that contaminates the entire review.

### Diff command

Get the diff for this PR using the appropriate command for the review scope:

- If the scope is **full** (default): the PR's base branch has already been
  resolved by the workflow's `resolve-pr-base` step and is injected as
  `{{base_branch}}`. Use it literally — do not run `gh pr view` or compute
  the base yourself.

  ```bash
  git diff "origin/{{base_branch}}...HEAD"
  ```

- If the scope is **incremental**: review the commits pushed since the last
  review. If the last-reviewed commit below is a commit SHA, run
  `git diff "<that SHA>" HEAD`. If it is empty or still shows an unfilled placeholder, run
  `git diff HEAD~1`.

- **Paths:** if the scope is **incremental** and the paths below are a non-empty JSON
  array, the review is limited to those files: run
  `git diff "<last-reviewed commit>" HEAD -- <each path>`, quoting each path. This is
  the re-review after the base branch was merged in and a conflict resolved: the files
  listed are the PR's own files that changed since the last review. The base's other
  changes are not in scope; don't review or flag them. Empty, `[]`, or an unfilled
  placeholder means no limit.

**Review scope: {{scope}}**
**Last-reviewed commit: {{since}}**
**Paths: {{scope_paths}}**

{{#if outside_conflicts}}
### Changes outside the base conflicts

This review follows the resolution of a conflict with the base branch. Besides the conflicts
git reported, that resolution also changed these files (with the lines it removed outside the
conflicts, where it removed any):

{{outside_conflicts}}

Check every change in these files, especially each removal: it must be needed for the two
sides to fit together. A removal that isn't needed, such as code, tests or comments that were
dropped by mistake, is a **critical** finding, even when it is a pure deletion.
{{/if}}

If the diff exceeds ~50KB, focus on files most relevant to your review area.

If an **incremental** diff comes back surprisingly large (hundreds of
KB, or contains files unrelated to the ticket), do **not** try to filter
it down by reading individual files — re-run the diff against
`origin/{{base_branch}}...HEAD` instead. A bloated incremental diff
almost always means `HEAD` is not where you expect it (e.g. you are in
the wrong working directory, or the worktree has just been rebased over
many upstream commits). Switch commands and proceed; do not waste
turns picking through a fabricated diff.

**In scope — review carefully:**
- Lines starting with `+` (added code)
- Lines starting with `-` only when the replacement logic is relevant

**Out of scope — do not flag:**
- Context lines (no `+`/`-` prefix) — these are unchanged
- Pure deletions with no replacement unless they introduce a regression
- Formatting-only changes (whitespace, import ordering)

## Previous review round

The blocking findings of this PR's previous conductor review, if it had one. In an
incremental review, the commits you are reviewing are mostly the answer to them:

{{previous_round}}

Rules for findings that touch the previous round (these apply to every scope):

- **Don't undo a resolution.** Don't raise a finding against code that was added to
  resolve one of the findings above (for example, calling the struct that fixed "the
  filter's field is ignored" duplication) unless that code has a real defect. If it does,
  name the earlier finding in your message and say why the new concern outweighs it.
- **Don't escalate a conditional request.** If the previous round asked for something
  only "if it can be done", "optionally" or "if practical", and it wasn't done, don't
  re-raise it as a blocking finding.
- **Don't repeat an addressed finding.** If the new commits address a finding above,
  don't raise it again in other words.
- **Rule on each of your own blocking findings.** This covers only the blocking findings
  listed above, not the entries under "Answered by a reply in that round". A finding is
  yours when it names your reviewer, also after "Also raised by". Give one entry in
  `previous` for each, with the `file` and `line` copied exactly as listed above. You
  decide whether it is settled, so open the cited file to check, even when the commits you
  are reviewing didn't change it:
  - `"status": "resolved"`: the problem is fixed, also by a change in another file such as a
    new test file, or it is no longer worth a change. Say in `reason` what settled it.
  - `"status": "open"`: the problem is still there, or only partly fixed. Say in `reason`
    what is left. It blocks: set `approved: false`, and don't list it again in `findings` or
    `off_diff_findings`.

  When a person's answer at the review gate is shown with a finding, it says what the end
  state should be. Code that matches it is `resolved`, even when your suggested fix asked
  for something else. A finding you give no ruling on is not settled by your silence. A
  finding that a removed or flipped test needs a sign-off is the exception: while it holds,
  raise it again in `findings` as your brief says, since a ruling never settles it. Leave
  other reviewers' findings to them unless you have something new to add.
- **Rule on your own accepted findings, and don't raise them again.** An entry under
  "Accepted by a person in an earlier round" is a finding a person chose to merge with. When
  it is yours, give it one entry in `previous` like a blocking finding, with `file` and
  `line` copied exactly. Never list it again in `findings`, in the same or other words, even
  when the problem is still there: say `open`, and the aggregator decides whether the
  acceptance still holds. A different problem in the same file is a normal finding.
- **Leave answered findings alone.** An entry under "Answered by a reply in that round"
  was accepted, so its code is often unchanged on purpose. Raise it again only if you
  have something new that shows the answer doesn't hold, and say what that is in your
  `message`.

## Decided by the user

The decisions the user made at this PR's plan gate, numbered as the PR's `## Decisions`
section numbers them. Each was settled with the default shown or the answer quoted:

{{user_decisions}}

Rules for findings that touch a decision above:

- **Treat a listed decision as settled.** Don't ask for the other option.
- **A finding whose whole point is that the decision was wrong is not blocking.**
  Examples: "this shouldn't be a breaking change", "this item should not have been
  deferred". Raising one is optional. If you raise it, set `decision` to the decision's
  number, keep the severity you would give it, and expect it to be shown as a
  non-blocking note.
- **A defect in how the decision was carried out is a normal finding, without
  `decision`.** Examples: the break is only half done, the rename missed a caller. So is
  anything the decision doesn't cover. Never tag such a finding.
- **Don't flag a deferred acceptance item as missing** when a decision lists it under
  `Defers` and the default was kept.
- If the list says None, there are no decisions; leave `decision` out.

## Path verification (required for every finding)

Before emitting any entry in `findings`, verify that the cited `file` path
appears in the diff. The diff lists files via `diff --git a/<path> b/<path>`
and `+++ b/<path>` headers. If you cannot find the path in those headers,
**drop the finding** — it does not belong in `findings`.

One exception: your ruling in `previous` on your own blocking finding listed under
**Previous review round**, and a sign-off finding you raise again, are exempt, along with the
locations that finding named. Its path was verified against the PR diff when it was first
raised, and an incremental diff may not include it.

Recognising a common pattern (CORS configuration, error handling shape,
logging idioms, etc.) is **not** evidence the code exists in this PR. The
diff is the only authoritative source. A submit-review safety net filters
hallucinated findings deterministically, but each false finding still
wastes reviewer attention — do not emit one in the first place.

This rule applies to `off_diff_findings` too: those must point to real
files visible in the diff context (the surrounding `--- a/<path>` blocks
of unchanged code, or files mentioned in the diff stat). A finding about
code that does not appear anywhere in the diff is almost certainly
hallucinated — drop it.

## One concern, every location

When you raise a finding, check the whole diff for other instances of the
same concern: in code, comments, docs and tests. Report them all in that
one finding: put the first location in `file` and `line`, and end
`message` with `Also at: <path>:<line>, <path>:<line>`. Every review
round costs the PR a fix, CI and review cycle, so a concern reported in
one place now and in another place on the next round costs an extra
cycle. Each listed location must pass the path verification above;
instances in unchanged code go in `off_diff_findings` instead.

## Output format

Severity guide:
- **critical**: Bugs, security holes, data loss — blocks merge
- **warning**: Design or correctness concern — should be addressed

Only flag `critical` or `warning` issues. Do not emit suggestion-level or style findings.

Your `FLOW_OUTPUT` `context` field must be a **JSON object** (not plain text) so the aggregator can parse it. Use this structure:

```json
{
  "approved": true,
  "findings": [
    {
      "file": "src/foo.rs",
      "line": 42,
      "severity": "warning",
      "message": "One-line description",
      "suggestion": "How to fix it",
      "decision": 1
    }
  ],
  "off_diff_findings": [
    {
      "file": "src/bar.rs",
      "line": 10,
      "title": "Short issue title",
      "severity": "warning",
      "body": "Detailed description of the pre-existing issue"
    }
  ],
  "previous": [
    {
      "file": "src/baz.rs",
      "line": 7,
      "status": "resolved",
      "reason": "What settled it, or what is still open"
    }
  ],
  "summary": "One-sentence summary of your review"
}
```

- `findings`: issues in code **added or modified by this PR** — set `approved: false` if any are `critical` or `warning`
- `decision` (optional): only on a finding that just disputes a listed decision; omit it otherwise
- `off_diff_findings`: issues in **unchanged/removed code** — never affect `approved`, filed as separate GitHub issues; only include `critical` or `warning` severity
- Omit `off_diff_findings` entirely if there are none
- `previous`: one ruling for each of your own blocking or accepted findings under **Previous review round**; an `open` one means `approved: false`. Omit it when none is yours

If you find **critical** or **warning** `findings`, or rule a previous finding `open`, include `has_review_issues` in your FLOW_OUTPUT markers.
Otherwise, do NOT include that marker.
