#!/usr/bin/env bash
set -euo pipefail
# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
source "$(lib_path lib-git-retry.sh)"
# shellcheck source=lib-check-text.sh
source "$(lib_path lib-check-text.sh)"

base="${FEATURE_BASE_BRANCH:-main}"

current_branch=$(git rev-parse --abbrev-ref HEAD)

# Fail loudly if HEAD is on the base branch — commits landed in the wrong place
if [ "$current_branch" = "$base" ]; then
  echo "ERROR: HEAD is on base branch '$base', not a feature branch — aborting to prevent corrupting base" >&2
  exit 1
fi

# Optional stricter check: verify against workflow-supplied branch name
if [ -n "${WORKTREE_BRANCH:-}" ] && [ "$current_branch" != "$WORKTREE_BRANCH" ]; then
  echo "ERROR: current branch '$current_branch' != expected '$WORKTREE_BRANCH' — aborting" >&2
  exit 1
fi

# Push base branch to origin if it doesn't exist there yet
if ! git ls-remote --exit-code --heads origin "$base" > /dev/null 2>&1; then
  echo "Base branch '$base' not found on origin — pushing it now…"
  git_push_retry -u origin "$base"
fi

# Fetch latest base ref for accurate comparison
git fetch origin "$base" --quiet

# Early exit if no commits ahead of base
ahead=$(git rev-list --count "origin/$base..HEAD")
if [ "$ahead" -eq 0 ]; then
  # plan_decisions is always emitted (#3484), so {{plan_decisions}} is never left literal;
  # likewise pr_created (#3629): nothing was created.
  echo "<<<FLOW_OUTPUT>>>"
  jq -cn --arg ctx "No commits ahead of $base — nothing to push or PR" \
    '{markers: ["no_changes"], context: $ctx, plan_decisions: "", pr_created: "false"}'
  echo "<<<END_FLOW_OUTPUT>>>"
  exit 0
fi

git_push_retry -u origin "$current_branch"

# With more than one commit, `gh pr create --fill` titles the PR from the branch
# name, and the squash merge makes that title the commit on base. Title it from
# the oldest commit's subject (implement writes it in conventional form) and keep
# --fill for the body. sed, not head: sed reads all input so git log can't hit
# SIGPIPE and fail the pipeline under pipefail.
pr_title=$(git log --reverse --no-merges --format=%s "origin/$base..HEAD" | sed -n 1p)

# The PR description comes from what the run produced (#3148, #3333): the plan's
# summary and risks, implement's summary of what it changed and what verify ran.
# pr-body.sh builds it from PRIOR_CONTEXTS; without usable contexts, fall back to
# --fill (the commits' bodies), as before.
build_pr_body() {
  # PR_BODY_BASE: the ## Workflow diagrams section draws the workflows changed since it (#4283).
  PR_BODY_BASE="origin/$base" lib_run "$(lib_path pr-body)"
}

# Warn (never fail) when the contexts can't be read, separately from the
# expected case of a workflow with no plan or implement step.
pr_body=""
pr_body_err=$(mktemp)
if ! pr_body=$(build_pr_body 2>"$pr_body_err"); then
  pr_body=""
  if [ -s "$pr_body_err" ]; then
    echo "WARNING: could not parse PRIOR_CONTEXTS ($(head -c 300 "$pr_body_err")); using the commit bodies for the PR description" >&2
  fi
elif [ -z "$pr_body" ]; then
  echo "WARNING: no plan or implement summary in PRIOR_CONTEXTS; using the commit bodies for the PR description" >&2
fi
rm -f "$pr_body_err"

# The plan gate's decisions, exported as plan_decisions so review-pr shows them to every
# reviewer (#3484). Same text as the PR body's ## Decisions section. Never fails the step.
plan_decisions=""
if ! plan_decisions=$(script=$(lib_path pr-body) && PR_BODY_SECTION=decisions lib_run "${script}" 2>/dev/null); then
  echo "WARNING: could not build the plan decisions for review-pr; reviewers will not see them" >&2
  plan_decisions=""
fi

pr_body_file=$(mktemp)
trap 'rm -f "$pr_body_file"' EXIT
if [ -n "$pr_body" ]; then
  printf '%s\n' "$pr_body" > "$pr_body_file"
  # The head the Summary describes: verify-and-merge refreshes the Summary when the head
  # has moved past it (#3471). The comment is hidden on GitHub; squash-merge strips it.
  printf '\n<!-- conductor-summary-head: %s -->\n' "$(git rev-parse HEAD)" >> "$pr_body_file"
  pr_args=(--base "$base" --body-file "$pr_body_file")
else
  pr_args=(--fill --base "$base")
fi
if [ -n "$pr_title" ]; then
  pr_args+=(--title "$pr_title")
fi

# Link the ticket so close-linked-issues.yml closes it on a release-branch merge.
# Only a numeric ID counts (rejects empty, Jira keys, an unsubstituted template).
# The line is added with `gh pr edit` after creating the PR, so it lands on both
# the built body and the --fill one. An existing PR's body is left alone.
#
# A ticket workflow (ticket-to-pr, quick-fix-pr) passes TICKET_SOURCE_ID; when the
# run has no ticket it arrives empty or as the unsubstituted {{ticket_source_id}}.
# Then a new PR gets no Closes line, so say so in the step output and the context
# instead of dropping it silently (#3711). An unset TICKET_SOURCE_ID (a workflow
# with no ticket) or a Jira key (a real ticket with no GitHub Closes line) gets
# no warning.
ticket_id="${TICKET_SOURCE_ID:-}"
no_ticket=0
if [ -n "${TICKET_SOURCE_ID+set}" ]; then
  case "$ticket_id" in
    ''|'{{'*'}}') no_ticket=1 ;;
  esac
fi
case "$ticket_id" in
  ''|*[!0-9]*) ticket_id="" ;;
esac
created=0
link_warning=""

# The title and body are checked before they are posted (#4176): text naming a private
# registered repo never goes to a public repo. With --fill, gh builds the body from the commits.
check_file=$(mktemp)
{
  [ -z "$pr_title" ] || printf '%s\n\n' "$pr_title"
  if [ -n "$pr_body" ]; then
    cat "$pr_body_file"
  else
    git log --no-merges --format='%s%n%n%b' "origin/$base..HEAD"
  fi
} > "$check_file"
if ! check_text_before_post "" "$check_file"; then
  rm -f "$check_file"
  echo "ERROR: not opening the PR: its title or description names a private registered repo (${CHECK_TEXT_MATCHES}). Reword the plan, the commits or the implement summary (docs/private-names.md) and resume." >&2
  exit 1
fi
rm -f "$check_file"

pr_create_err=$(mktemp)
if pr_url=$(gh pr create "${pr_args[@]}" 2>"$pr_create_err"); then
  created=1 # pr_url already set from stdout
else
  exit_code=$?
  if grep -qi "already exists" "$pr_create_err"; then
    pr_url=$(gh pr view --json url -q .url)
  else
    cat "$pr_create_err" >&2
    rm -f "$pr_create_err"
    exit $exit_code
  fi
fi
rm -f "$pr_create_err"

if [ "$created" -eq 1 ] && [ -n "$ticket_id" ]; then
  if body=$(gh pr view "$pr_url" --json body -q .body); then
    if grep -qiE "(close[sd]?|fix(e[sd])?|resolve[sd]?):?[[:space:]]+#${ticket_id}([^0-9]|$)" <<< "$body"; then
      : # body already links the ticket
    else
      if [ -n "$body" ]; then
        new_body="$body"$'\n\n'"Closes #${ticket_id}"
      else
        new_body="Closes #${ticket_id}"
      fi
      if ! printf '%s\n' "$new_body" | gh pr edit "$pr_url" --body-file - >/dev/null; then
        link_warning=" (warning: could not add Closes #${ticket_id})"
      fi
    fi
  else
    link_warning=" (warning: could not add Closes #${ticket_id})"
  fi
  if [ -n "$link_warning" ]; then
    echo "WARNING: could not add 'Closes #${ticket_id}' to $pr_url" >&2
  fi
fi

if [ "$created" -eq 1 ] && [ "$no_ticket" -eq 1 ]; then
  echo "WARNING: no ticket linked: the PR has no Closes line ($pr_url)" >&2
  link_warning=" (warning: no ticket linked: the PR has no Closes line)"
fi

# pr_url and pr_number let hook-context.sh pass the PR to the hooks after the push (#3620):
# ticket-to-pr starts before the PR exists, so {{pr_number}} isn't an input there.
pr_number=$(printf '%s' "$pr_url" | sed -n 's#.*/pull/\([0-9][0-9]*\).*#\1#p')

# Whether this step created the PR (#3629): the pr_created marker (for `if push-and-pr.pr_created`)
# and a pr_created "true"/"false" field. hook-context.sh passes it to the hooks, so a
# hook-after-pr-opened can act only on a new PR. A PR that was already open gives "false".
if [ "$created" -eq 1 ]; then
  pr_state="PR created at $pr_url"
else
  pr_state="PR already open at $pr_url"
fi

echo "<<<FLOW_OUTPUT>>>"
jq -cn --arg ctx "$pr_state$link_warning" --arg pd "$plan_decisions" \
  --arg url "$pr_url" --arg num "$pr_number" --arg created "$created" \
  '{markers: (if $created == "1" then ["pr_created"] else [] end), context: $ctx,
    plan_decisions: $pd, pr_url: $url, pr_number: $num,
    pr_created: (if $created == "1" then "true" else "false" end)}'
echo "<<<END_FLOW_OUTPUT>>>"
