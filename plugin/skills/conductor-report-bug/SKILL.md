---
name: conductor-report-bug
description: Report a bug in conductor to devinrosen/conductor-ai from any account or machine, with the versions and evidence the rules ask for and a private-name check before anything is posted. Use when the user says "report this bug to conductor", "file a conductor bug", "open an issue on conductor for this" or similar. It is not /conductor-postmortem, which reviews a session's workflow runs.
---

# conductor-report-bug

File one bug report in `devinrosen/conductor-ai`, written so that it makes sense without this machine and names nothing private.

**The rules are in `docs/reporting-bugs.md`** of devinrosen/conductor-ai: what a report has, and what must not be in it. Read it before writing, from a conductor-ai checkout if there is one, or with:

```bash
gh api repos/devinrosen/conductor-ai/contents/docs/reporting-bugs.md -H 'Accept: application/vnd.github.raw'
```

This skill follows that doc and doesn't repeat its lists. Where they differ, the doc wins.

**Nothing is posted without a person's clear yes** (step 4). With no person to ask, nothing is posted: the files are left and their path is reported.

A bug in the workflow engine itself goes to `runkon/runkon`, not here, by the rule in [conductor-postmortem](../conductor-postmortem/SKILL.md#3-classify-and-route) (section "3. Classify and route"). Follow that rule; for such a bug, use `/conductor-postmortem` or file in `runkon/runkon` with the same checks.

## 1. Collect the versions and the evidence

- `conductor --version`.
- The pipeline base, when the repo has a `.conductor/pipeline.toml` with a `base` pin; otherwise "none".
- The operating system: `uname -sr` on Linux, `sw_vers -productVersion` on macOS.
- The command that failed, the exact error, and the few log lines that show it. Copy them from the session, the step log (`conductor_get_step_log`) or the run; don't point at a local path or run instead of copying.
- How to repeat it, or "seen once", and the impact: whether it blocks work, and the workaround.

Keep what was seen apart from what is a guess from the start. Ask the person for anything missing rather than inventing it.

## 2. Search open and closed issues

```bash
gh issue list --repo devinrosen/conductor-ai --state all --search "<key terms>" --limit 20 --json number,title,state,url
```

Try two or three sets of terms (the error text, the command, the feature). When an issue already covers the problem, open or closed, offer a comment on it with the new evidence instead of a new issue (`gh issue comment <number> --repo devinrosen/conductor-ai --body-file <file>`). A closed one that came back is worth saying so in the comment. The comment goes through steps 3 and 4 like a new issue.

## 3. Write the report to files and check them

Write the title and the body to two files in a new directory under `$TMPDIR`, for example `$TMPDIR/conductor-bug-<timestamp>/title.txt` and `body.md`. The body has the parts the doc lists, with "What was seen" and "What is a guess" as separate headings, and an idea for a fix marked as an idea. Set no milestone and no priority.

Check each file:

```bash
conductor github check-text --repo devinrosen/conductor-ai --file "$dir/title.txt"
conductor github check-text --repo devinrosen/conductor-ai --file "$dir/body.md"
```

- **Exit 0:** the check found no private registered name.
- **Exit 1:** refused. Each `match:` line names a private name. Reword the text generically (for example "a downstream iOS repo, run `01…`"), check again, and never post the matched names. Never get around a refusal: no splitting the text, no spelling tricks, no posting through another tool or account. It always means reword.
- **Exit 2:** the target or the file couldn't be read. Stop and say so; don't post unchecked.

Then read the text yourself against the doc's "What must not be in it". `check-text` knows only the repos registered on this machine and the ticket prefixes declared here, so a company, a customer, a person, an address, a key or an unregistered repo passes it. Reword those too.

## 4. Show the whole text and post only after a clear yes

Show the person the whole title and body as they will be posted, and the issue it would comment on if it is a comment. Post only after a clear yes. A change they ask for means writing the files again and going back to step 3.

**With no person to ask** (a headless `claude -p` run, an unattended agent, nobody answering), don't post. Leave the files where they are and say where: the directory, and the `gh` command that would file them.

## 5. File it with the label needs-triage

```bash
gh issue create --repo devinrosen/conductor-ai --title "$(cat "$dir/title.txt")" --body-file "$dir/body.md" --label needs-triage
```

An account without write access to the repo can't set labels, so this can fail on the label. Then file it again without `--label`, and tell the person the issue has no label. Never set a milestone or an assignee.

When conductor-ai is registered on this machine, `conductor_create_gh_issue` (with `labels: ["needs-triage"]`) may be used instead; it runs the same private-name check itself.

## Report

End with the link to the issue or the comment, whether it has the label, or the path of the files that were left and why nothing was posted.
