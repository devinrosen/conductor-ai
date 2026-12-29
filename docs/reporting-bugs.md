# Reporting a bug in conductor

This page says what a bug report for conductor has to contain and what must not be in it. It is
for people and agents who file from any account or machine, not only the owner's own sessions. It
is the one place with these rules: the [issue form](../.github/ISSUE_TEMPLATE/bug.yml) and the
`/conductor-report-bug` plugin skill follow it.

## What a report has

- **One problem**, with what happened and what was expected. Two problems are two reports.
- **Versions:** conductor (`conductor --version`), the repo's pipeline base if it uses one (the
  `base` pinned in its `.conductor/pipeline.toml`), and the operating system.
- **Evidence:** the command, the exact error and the few log lines that show it. The report has to
  make sense without the reporter's machine: a run ID may be named, but nothing may depend on it.
  A local log path, a run ID or a worktree that only the reporter can open is not evidence by
  itself; copy the lines that matter.
- **How to repeat it,** or "seen once".
- **What was seen and what is a guess,** in separate parts. A guess at the cause is welcome, but
  written as a guess, never as the cause.
- **Impact:** whether it blocks work, and the workaround if there is one.

A reporter sets no milestone and no priority, and doesn't design the fix. An idea for one is
welcome, marked as an idea.

## What must not be in it

- Names of private repos, companies, customers and people.
- Ticket keys from another tracker (Jira, Linear and the like).
- Internal addresses: host names, URLs and IP addresses of a private network.
- Keys and tokens.
- Code or log lines from a private repo beyond the error itself.

Describe what is private generically instead, for example "a downstream iOS repo, run `01…`".
GitHub keeps an edited issue's history, so text removed after posting is still there.

### What `check-text` can't know

`conductor github check-text --repo devinrosen/conductor-ai --file <file>` refuses a text that
names a private repo ([how it works](private-names.md)). It knows only the names of the repos
registered on the machine it runs on and the ticket prefixes declared there. It doesn't know a
company, a customer, a person, an address, a key or a repo that isn't registered. So passing it
isn't enough: the text still has to be read for the rest of the list above.

## Where a report goes

- **A person** opens a [new issue](https://github.com/devinrosen/conductor-ai/issues/new/choose)
  and picks the bug form, which has a field for each item above.
- **An agent** uses the `/conductor-report-bug` skill of the conductor plugin. `gh issue create
  --body` skips the form, and the skill does the checks above before anything is posted.
- Either way the issue gets the label `needs-triage`, which means nobody has read it yet. An
  account without write access to the repo can't set labels; its report is filed without one.
- A bug in the workflow engine itself goes to `runkon/runkon`, by the rule in
  [conductor-postmortem](../plugin/skills/conductor-postmortem/SKILL.md#3-classify-and-route).
