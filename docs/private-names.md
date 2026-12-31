# Private repo names in public posts

Conductor refuses to post text that names a private registered repo to a public repo's issues,
PRs, comments or reviews (#4176). Evidence copied from the repo where a problem showed up (a
ticket key, a link to its issue, the repo's name) otherwise ends up in a public repo, and GitHub
keeps an edited issue's history, so deleting the text later doesn't remove it.

Nothing needs keeping up to date: conductor already knows every registered repo, and it asks `gh`
which of them are private.

## What counts as a private name

A registered repo is treated as **private** when `gh` says it is, and also when its visibility
can't be read (`gh` missing, not signed in, no access, offline, or a remote that isn't on GitHub).
For every such repo, these are its names:

| Name | Example | Matches |
|---|---|---|
| Its conductor slug | `acme-ios` | the whole word, any case |
| Its GitHub name, when it differs from the slug | `ios-app` | the whole word, any case |
| `owner/name` | `acme/ios-app` | the whole word, any case |
| A link to it, its issues or its PRs | `github.com/acme/ios-app/issues/12` | anything starting `github.com/owner/name` |
| Its owner, when every registered repo of that owner is private | `acme` | the whole word, any case |
| A ticket key of a declared prefix | `ABC-123` for prefix `ABC` | `PREFIX-<digits>` only |

*The whole word* means the characters on either side aren't letters, digits, `_` or `-`. So the
slug `acme-ios` matches in "seen in acme-ios." but not in `my-acme-ios-fork`, and the prefix `ABC`
matches `ABC-123` and `abc-7` but not `XABC-123`, `ABCD-1`, `ABC-12x` or a bare `ABC`. An owner
with one public registered repo isn't a name: it is public already.

Never names: run IDs (`01…` ULIDs are local to the machine), file paths, and the target repo's own
names and owner.

A short or common slug (`web`, `api`) can refuse a harmless post. The cost is a reword.

### Declaring ticket prefixes

Conductor can't know an outside tracker's ticket keys (Jira, Linear), so a repo declares them in
`~/.conductor/config.toml`:

```toml
[repos.acme-ios]
ticket_prefixes = ["ABC", "IOS"]
```

The key is the repo's conductor slug. The prefixes count only while the repo is private (or of
unknown visibility).

## Which writes are checked

The check runs before a post to a repo that is **public**, or whose visibility can't be read:

- `conductor_create_gh_issue` (MCP) and `conductor agent create-issue` (CLI). Both go through
  `conductor_core::agent::create_issue`, which calls `github::create_github_issue`. That checks
  the title and body before it creates anything.
- `conductor github check-text`, for any other text ([reference](cli/github.md)).
- Every base pipeline script that posts an issue, a PR title or description, a comment, a review
  or a squash commit message. They call `check-text` through `lib-check-text.sh`. With an older
  conductor that has no `github check-text`, or none at all, they post with a warning; any other
  failure of the check refuses the post.
- The agent briefs and plugin skills that post with `gh` are told to run `check-text` first and to
  reword on a refusal. `.conductor/tests/test-agent-briefs.sh` fails when a brief that posts
  doesn't name it.

**A write to a private repo is never checked**, whatever it names. A target that isn't
registered is looked up with `gh` all the same; when its visibility can't be read, it is checked
like a public repo, and the refusal says so.

## `conductor github check-text`

```bash
conductor github check-text --repo devco/open-lib --file body.md
printf '%s' "$text" | conductor github check-text --repo open-lib
```

`--repo` takes a registered slug or `owner/name`. Left out, the repo is the registered repo of the
current directory (a worktree or the main checkout), else the directory's `origin` remote. The
text comes from `--file`, else stdin.

| Exit | Meaning |
|---|---|
| 0 | The text may be posted, or the target is private |
| 1 | Refused: one `match: <word> (<what it names>)` line per name on stdout, the reason on stderr |
| 2 | The target or the text couldn't be read |

## The visibility cache

Visibilities are cached in `~/.conductor/cache/repo-visibility.json`, keyed by `owner/name`, with
the time each was read. An entry older than a day is read again with
`gh api repos/<owner>/<name> --jq .private`, so the first check of a day costs one `gh` call per
registered repo. A failed read is remembered for an hour, so an offline machine doesn't run `gh` on every
check: the repo counts as private for its names until a read works. `conductor repo register` (and `conductor_register_repo`) reads the new repo's visibility at
once. The file only saves work; deleting it is safe.

## After a refusal

The error lists each matched word and what it names, for example:

```text
refused to post to devco/open-lib: the text names a private registered repo:
  - `acme-ios` (slug of the private registered repo `acme-ios`)
  - `ABC-123` (ticket key of the private registered repo `acme-ios`)
Describe it generically instead, such as "a downstream iOS repo, run `01…`". Run IDs are fine.
Nothing was rewritten or posted.
```

Reword the text and post again. Describe the repo by what it is ("a downstream iOS repo"), and
point at a local run ID rather than a ticket key or a link. Nothing is rewritten for you. In a
workflow run, the step that refused fails (or stops) with this message; fix the text where it came
from (the plan, the commits, the findings) and resume the run.
