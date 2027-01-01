#!/usr/bin/env bash
# What the test-verify-and-merge-*.sh files share (#4696): the stub gh and its sleep and date,
# the review bodies, new_case, the run_* helpers of the scripts more than one of them runs, and the
# values they share. Sourced after lib.sh; it has no cases of its own. Sourcing it writes the stubs and
# makes the repository and its origin, once per test file; each case gets links to the stubs and a
# copy of both repositories (#4739, tested in test-lib-verify-and-merge.sh).
#
# Those files test check-pr-ready.sh, wait-for-pr-checks.sh, post-verification.sh, check-summary.sh,
# update-pr-summary.sh, merge-gate.sh, record-gate-answer.sh, sync-base.sh, push-base-merge.sh,
# acceptance-fix.sh, squash-merge.sh, and since #4216 record-prepared.sh, read-prepared.sh,
# prepared-outcome.sh, post-prepared.sh and stop-prepare-again.sh, end to end against a stub gh
# (#3407), the env of verify-and-merge's block for a conflict at the start (#3869), its one fix after
# a failed verification with its child workflows (#3876), and its wait for still-running checks after
# verify-acceptance, with post-verification reading the report from prior_contexts (#4187). Since
# #4216 those blocks live in prepare-merge, and merge-prepared and the verify-and-merge wrapper have
# structural checks of their own. They were one file, test-verify-and-merge.sh, until #4696.
# shellcheck shell=bash

# The stub gh, driven by files in $GH_STUB_DIR:
#   pr.json       what `gh pr view` prints (merged: state/mergeCommit are overridden once `gh pr merge` ran)
#   mergeable.seq/  numbered files (0, 1, ...), one consumed per `gh pr view` without --jq, the last
#                 repeating: each overrides pr.json's mergeable, and `-` leaves the field out (#4628)
#   reviews.json  one JSON array: the PR's reviews
#   nodes.json    comment delivery: the PR's GraphQL issue comment nodes (printed one per line)
#   checks.json   what `gh pr checks --required` prints (checks.rc: its exit code, checks.err: its stderr)
#   checks.seq/   instead of checks.json: numbered files (N, N.rc, N.err: its stderr), one consumed per call, the last repeating
#   checks.calls  written: one line per `gh pr checks --required`
#   all_checks.json, .rc, .err, .seq/, .calls  the same for `gh pr checks` without --required
#                 (default []), with a counter of its own, all_checks.n
#                 (`gh pr view` prints all of pr.json, or one value with `--jq .baseRefName`, which
#                 base_fail makes fail, or `--jq .body`)
#   issues/N      the state of issue N (OPEN unless the file says CLOSED)
#   comments.json existing PR comments (default [])
#   inline.json   the PR's inline review comments (default [])
#                 (both printed one per line when the call passes --jq, as `--jq '.[]'` does)
#   comment       written: the body of `gh pr comment` (comment_fail makes it fail)
#   edited        written: the body file of `gh pr edit` (edit_fail makes it fail)
#   merge         written: the arguments of a `gh pr merge` that succeeded; merge.body is its body file
#   merge.attempts  written: one line per `gh pr merge`
#   merge_refuse  makes the next `gh pr merge` fail with "the base branch policy prohibits the merge",
#                 once: it is removed, so the merge after it succeeds (#4269)
#   rules.contexts  the contexts the base branch's rulesets require, one per line, for
#                 `gh api repos/R/rules/branches/B` (default none); rules_fail makes it fail with a 403;
#                 rules.calls written: one line per call (#4269)
#   protection.json  the classic protection's required_status_checks (default: a 404, not
#                 protected); protection_fail makes it fail with a 403
#   run.json, jobs.json, jobs.2.json, job.log  the Actions run behind a failing check, its jobs in
#                 attempts 1 and 2 and every job's log (lib-ci-rerun.sh, #4304; without run.json
#                 the calls fail). actions.calls written: one line per such call
#   reruns        written: the arguments of each `gh run rerun`, which moves run.json to attempt 2
#   check_run.json  `gh api repos/R/check-runs/ID`, a cancelled check run (default: that ID on the
#                 PR's head); check_run_fail makes it fail. head_check_runs.json
#                 `gh api repos/R/commits/SHA/check-runs?...`, the commit's runs of a name (default
#                 none). check_runs.calls written: one line per either call (lib-pr-checks.sh, #4775)
#   closed        written: one line per `gh issue close`
#   norepo        written: one line per call (but `repo view`, and a `gh api` whose path names
#                 the repo) that came without --repo
#   views         written: the number of each `gh issue view`
#   rm_on_merge   holds a directory that `gh pr merge` removes (a worktree cleaned up under the run)
#   issues/N      FAIL makes `gh issue view N` fail
#   issues/N.close_after  holds a number of views after which issue N reads as CLOSED
#   no_default_branch  makes `gh repo view --json defaultBranchRef` fail (otherwise it is main)
#   slept         written: the arguments of each `sleep` (a stub that logs, then sleeps)
#   clock         the fake clock, in seconds, when FAKE_CLOCK names it (run_wait sets it, #4224):
#                 the stub `sleep` adds its argument to it instead of sleeping (and fails after 500
#                 sleeps, so a case whose time never advances can't hang), and the stub `date`
#                 answers `date +%s` with it. Without FAKE_CLOCK both use the real commands.
# Without --repo, a call from a deleted cwd fails like real gh does.
# Any call it doesn't know fails loudly, so a test can't reach the network.
#
# write_shared_stubs — write every stub command once per test file, into SHARED_STUBS. The cases link
# to them, because macOS checks a newly written script at its first start, which is slow (#4739).
# They are read-only, so a case that writes through its link fails instead of changing the stub of
# the cases after it.
SHARED_STUBS=$(scratch_dir)
write_shared_stubs() {
  cat > "$SHARED_STUBS/gh" <<'STUB'
#!/usr/bin/env bash
d="${GH_STUB_DIR:?}"
has_repo=""
args=()
while [ $# -gt 0 ]; do
  case "$1" in
    --repo|-R) has_repo=1; shift 2 ;;
    *) args+=("$1"); shift ;;
  esac
done
set -- ${args[@]+"${args[@]}"}
# A `gh api repos/OWNER/NAME/...` path names the repo itself (one with gh's {owner} placeholder doesn't).
case "$1 $2" in "api repos/{owner}/"*) ;; "api repos/"*) has_repo=1 ;; esac
if [ -z "$has_repo" ] && [ "$1 $2" != "repo view" ]; then
  echo "$*" >> "$d/norepo"
  if [ ! -d "$PWD" ]; then
    echo "failed to run git: fatal: Unable to read current working directory" >&2
    exit 1
  fi
fi
case "$1 $2" in
  "repo view")
    case "$*" in
      *defaultBranchRef*)
        [ -f "$d/no_default_branch" ] && { echo "gh stub: HTTP 404 not found" >&2; exit 1; }
        echo main ;;
      *) echo "o/r" ;;
    esac
    exit 0 ;;
  "pr list") jq -r '.number' "$d/pr.json"; exit 0 ;;
  "pr view")
    case " $* " in
      *" --jq .baseRefName "*)
        [ -f "$d/base_fail" ] && { echo "gh stub: HTTP 404 not found" >&2; exit 1; }
        jq -r '.baseRefName' "$d/pr.json"; exit 0 ;;
      *" --jq .body "*) jq -r '.body' "$d/pr.json"; exit 0 ;;
    esac
    if [ -d "$d/mergeable.seq" ]; then
      n=$(cat "$d/mergeable.n" 2>/dev/null || echo 0)
      last=$(ls "$d/mergeable.seq" | sort -n | tail -1)
      [ "$n" -gt "$last" ] && n=$last
      echo $((n + 1)) > "$d/mergeable.n"
      jq -c --arg m "$(cat "$d/mergeable.seq/$n")" 'if $m == "-" then del(.mergeable) else .mergeable = $m end' "$d/pr.json"
      exit 0
    fi
    if [ -f "$d/merge" ]; then
      jq -c '.state = "MERGED" | .mergeCommit = {oid: "feedface00000000000000000000000000000000"}' "$d/pr.json"
    else
      cat "$d/pr.json"
    fi
    exit 0 ;;
  "pr checks")
    case " $* " in *" --required "*) f=checks ;; *) f=all_checks ;; esac
    echo "$*" >> "$d/$f.calls"
    if [ -d "$d/$f.seq" ]; then
      n=$(cat "$d/$f.n" 2>/dev/null || echo 0)
      last=$(ls "$d/$f.seq" | grep -vE '\.(rc|err)$' | sort -n | tail -1)
      [ "$n" -gt "$last" ] && n=$last
      cat "$d/$f.seq/$n"
      [ -f "$d/$f.seq/$n.err" ] && cat "$d/$f.seq/$n.err" >&2
      rc=$(cat "$d/$f.seq/$n.rc" 2>/dev/null || echo 0)
      echo $((n + 1)) > "$d/$f.n"
      exit "$rc"
    fi
    if [ "$f" = all_checks ] && [ ! -f "$d/$f.json" ]; then echo '[]'; exit 0; fi
    cat "$d/$f.json"
    [ -f "$d/$f.err" ] && cat "$d/$f.err" >&2
    exit "$(cat "$d/$f.rc" 2>/dev/null || echo 0)" ;;
  "api graphql") jq -c '.[]' "$d/nodes.json"; exit 0 ;;
  "run rerun")
    echo "$*" >> "$d/reruns"
    jq '.run_attempt = 2' "$d/run.json" > "$d/run.new" && mv "$d/run.new" "$d/run.json"
    exit 0 ;;
  "api --allow-escape-sequences") echo "$*" >> "$d/actions.calls"; cat "$d/job.log"; exit $? ;;
  "api repos/"*)
    case "$2" in
      */commits/*/check-runs"?"*)
        echo "$2" >> "$d/check_runs.calls"
        if [ -f "$d/head_check_runs.json" ]; then cat "$d/head_check_runs.json"; else echo '{"check_runs":[]}'; fi
        exit 0 ;;
      */check-runs/[0-9]|*/check-runs/[0-9]*[0-9])
        echo "$2" >> "$d/check_runs.calls"
        [ -f "$d/check_run_fail" ] && { echo "gh stub: HTTP 502 check run" >&2; exit 1; }
        if [ -f "$d/check_run.json" ]; then cat "$d/check_run.json"
        else jq -nc --arg id "${2##*/}" --arg h "$(jq -r '.headRefOid' "$d/pr.json")" '{id: ($id | tonumber), head_sha: $h}'; fi
        exit 0 ;;
      */actions/runs/*|*/check-runs/*)
        echo "$*" >> "$d/actions.calls"
        case "$2" in
          */check-runs/*) echo '[]' ;;
          */attempts/1/jobs*) cat "$d/jobs.json" ;;
          */jobs*) if [ "$(jq -r '.run_attempt' "$d/run.json")" = 1 ]; then cat "$d/jobs.json"; else cat "$d/jobs.2.json"; fi ;;
          *) cat "$d/run.json" ;;
        esac
        exit $? ;;
      */protection/required_status_checks)
        [ -f "$d/protection_fail" ] && { echo "gh: Resource not accessible by integration (HTTP 403)" >&2; exit 1; }
        [ -f "$d/protection.json" ] || { echo '{"message":"Branch not protected"}'; echo "gh: Branch not protected (HTTP 404)" >&2; exit 1; }
        jq -r '(.contexts // [])[], ((.checks // [])[] | .context)' "$d/protection.json"
        exit 0 ;;
      */rules/branches/*)
        echo "$2" >> "$d/rules.calls"
        [ -f "$d/rules_fail" ] && { echo "gh: Resource not accessible by integration (HTTP 403)" >&2; exit 1; }
        [ -f "$d/rules.contexts" ] && cat "$d/rules.contexts"
        exit 0 ;;
    esac ;;
  "api --paginate")
    case "$*" in
      *issues/*/comments*|*pulls/*/comments*)
        case "$*" in *issues/*) f="$d/comments.json" ;; *) f="$d/inline.json" ;; esac
        [ -f "$d/comments_fail" ] && { echo "gh stub: HTTP 502 comments" >&2; exit 1; }
        [ -f "$f" ] || f=/dev/null
        case " $* " in
          *" --jq "*) jq -c '.[]' "$f" ;;
          *) [ -s "$f" ] && cat "$f" || echo '[]' ;;
        esac ;;
      *) cat "$d/reviews.json" ;;
    esac
    exit 0 ;;
  "pr edit")
    [ -f "$d/edit_fail" ] && { echo "gh stub: edit failed" >&2; exit 1; }
    while [ $# -gt 0 ]; do [ "$1" = "--body-file" ] && cp "$2" "$d/edited"; shift; done
    exit 0 ;;
  "pr comment")
    [ -f "$d/comment_fail" ] && { echo "gh stub: HTTP 403 forbidden" >&2; exit 1; }
    while [ $# -gt 0 ]; do [ "$1" = "--body-file" ] && cp "$2" "$d/comment"; shift; done
    exit 0 ;;
  "pr merge")
    echo "$*" >> "$d/merge.attempts"
    if [ -f "$d/merge_refuse" ]; then
      rm -f "$d/merge_refuse"
      echo "X Pull request o/r#7 is not mergeable: the base branch policy prohibits the merge." >&2
      exit 1
    fi
    echo "$*" > "$d/merge"
    [ -f "$d/rm_on_merge" ] && rm -rf "$(cat "$d/rm_on_merge")"
    while [ $# -gt 0 ]; do [ "$1" = "--body-file" ] && cp "$2" "$d/merge.body"; shift; done
    exit 0 ;;
  "issue view")
    echo "$3" >> "$d/views"
    if grep -q FAIL "$d/issues/$3" 2>/dev/null; then echo "gh stub: HTTP 404 not found" >&2; exit 1; fi
    if [ -f "$d/issues/$3.close_after" ] && [ "$(grep -cx "$3" "$d/views")" -gt "$(cat "$d/issues/$3.close_after")" ]; then
      echo CLOSED; exit 0
    fi
    cat "$d/issues/$3" 2>/dev/null || echo OPEN; exit 0 ;;
  "issue close") echo "$3" >> "$d/closed"; echo CLOSED > "$d/issues/$3"; exit 0 ;;
esac
echo "gh stub: unexpected call: $*" >&2
exit 1
STUB
  cat > "$SHARED_STUBS/sleep" <<'STUB'
#!/usr/bin/env bash
echo "$*" >> "${GH_STUB_DIR:?}/slept"
if [ -n "${FAKE_CLOCK:-}" ]; then
  if [ "$(wc -l < "${GH_STUB_DIR}/slept")" -gt 500 ]; then
    echo "sleep stub: too many sleeps (fake clock)" >&2
    exit 1
  fi
  echo $(( $(cat "${FAKE_CLOCK}") + $1 )) > "${FAKE_CLOCK}"
  exit 0
fi
exec /bin/sleep "$@"
STUB
  cat > "$SHARED_STUBS/date" <<'STUB'
#!/usr/bin/env bash
if [ -n "${FAKE_CLOCK:-}" ] && [ "$#" -eq 1 ] && [ "$1" = "+%s" ]; then
  cat "${FAKE_CLOCK}"
  exit 0
fi
exec /bin/date "$@"
STUB
  # answer_conductor, below, says what this one answers.
  cat > "$SHARED_STUBS/answer-conductor" <<'STUB'
#!/usr/bin/env bash
d="${GH_STUB_DIR:?}"
echo "$*" >> "$d/answer.calls"
case "$1 $2" in
  "pipeline accepted-tests")
    [ -f "$d/tests_fail" ] && { cat "$d/tests_fail" >&2; exit 1; }
    if [ -f "$d/tests.json" ]; then cat "$d/tests.json"
    else echo '{"accepted_tests":[],"open_tests":[],"new_acceptances":[],"section":"","warnings":[]}'; fi ;;
  "pipeline pr-body") echo "new body" ;;
  *) echo "conductor stub: unexpected call: $*" >&2; exit 1 ;;
esac
STUB
  chmod 555 "$SHARED_STUBS"/* || die "chmod of the shared stubs failed"
}
write_shared_stubs

# write_stub DIR — a stub folder for one case: DIR/bin with links to the shared gh, sleep and date. A
# case that wants another stub replaces the link (`rm` it first, or `ln -sf`), never writes onto it.
write_stub() { # DIR
  mkdir -p "$1/bin" "$1/issues"
  ln -sf "$SHARED_STUBS/gh" "$SHARED_STUBS/sleep" "$SHARED_STUBS/date" "$1/bin/" || die "linking the stubs failed"
}

b64() { printf '%s' "$1" | base64 | tr -d '\n'; }

# review_body APPROVED — a conductor review body with the data payload.
review_body() {
  local payload
  payload=$(jq -nc --argjson a "$1" '{v: 1, overall_approved: $a, blocking_findings: [], summary: "s"}')
  printf 'review\n\n<!-- conductor-review -->\n\n<!-- conductor-review-data:v1 %s -->' "$(b64 "$payload")"
}

# review_body_blocking FINDINGS_JSON [EXTRA_JSON] — a Changes Requested review body whose payload
# has these blocking findings (#3870).
review_body_blocking() {
  local payload extra="${2:-}"
  [ -n "$extra" ] || extra='{}'
  payload=$(jq -nc --argjson f "$1" --argjson extra "$extra" \
    '{v: 1, overall_approved: false, incomplete: false, blocking_findings: $f, summary: "s"} + $extra')
  printf '## Conductor Review Swarm — Changes Requested\n\nfindings\n\n<!-- conductor-review -->\n\n<!-- conductor-review-data:v1 %s -->' "$(b64 "$payload")"
}
# Blocking findings for those reviews. BF1's message must never reach a refusal: the queue reads
# "a person must approve" as a request for a sign-off.
BF1='{"reviewer":"review-architecture","file":"src/a.rs","line":10,"severity":"warning","message":"a person must approve this layering"}'
BF2='{"reviewer":"review-security","file":"src/b.rs","line":3,"severity":"critical","message":"unchecked path"}'
# blocked_review COMMIT FINDINGS_JSON [EXTRA_JSON] [ID] [AT] — one review entry with blocking findings.
blocked_review() {
  review "${4:-1}" MEMBER CHANGES_REQUESTED "$1" "$(review_body_blocking "$2" "${3:-}")" "${5:-2026-01-02T00:00:00Z}"
}
# refusal_names_no_message — a refusal lists findings by reviewer file:line only.
refusal_names_no_message() {
  case "$STDERR" in *"a person must approve"*) fail "a refusal quoted a finding's message: $STDERR" ;; esac
}

# review ID ASSOC STATE COMMIT BODY AT
review() {
  jq -nc --argjson id "$1" --arg assoc "$2" --arg state "$3" --arg commit "$4" --arg body "$5" --arg at "${6:-2026-01-02T00:00:00Z}" \
    '{id: $id, user: {login: "bot"}, author_association: $assoc, state: $state, commit_id: $commit, body: $body, submitted_at: $at}'
}

# make_template — make the repository and the bare origin that new_case copies, once per test file:
# branch feature, one commit ahead of origin/main, with the recipe committed. The base branch
# release/0.22.2 exists on origin and is contained in feature. Git's sample hooks are removed: they
# are about half of the files to copy.
make_template() {
  TEMPLATE_REPO=$(scratch_repo)
  TEMPLATE_ORIGIN=$(scratch_dir)
  need_path "$TEMPLATE_REPO" "make_template: repo"
  need_path "$TEMPLATE_ORIGIN" "make_template: origin"
  git init -q --bare "$TEMPLATE_ORIGIN" >/dev/null 2>&1 \
    && git -C "$TEMPLATE_REPO" remote add origin "$TEMPLATE_ORIGIN" \
    && commit_file "$TEMPLATE_REPO" README.md base init \
    && git -C "$TEMPLATE_REPO" push -q origin main \
    && git -C "$TEMPLATE_REPO" checkout -q -b feature \
    && commit_file "$TEMPLATE_REPO" .conductor/verify-recipe.md recipe "recipe" \
    && git -C "$TEMPLATE_REPO" push -q origin main:release/0.22.2 \
    && TEMPLATE_HEAD=$(git -C "$TEMPLATE_REPO" rev-parse HEAD) \
    && rm -f "$TEMPLATE_REPO"/.git/hooks/*.sample "$TEMPLATE_ORIGIN"/hooks/*.sample \
    || die "making the template repository failed"
}
# Called here and not by the first new_case, which could run in a subshell and lose the variables.
make_template

# new_case — a repo and an origin of its own, copied from the template (make_template), with an
# approved review on its head, passing checks and an open PR. Its stubs are links (write_stub).
# An empty path stops the file before the first cd or git (#4784).
new_case() {
  repo=$(scratch_dir)
  origin=$(scratch_dir)
  need_path "$repo" "new_case: repo"
  need_path "$origin" "new_case: origin"
  cp -R "$TEMPLATE_REPO/." "$repo/" && cp -R "$TEMPLATE_ORIGIN/." "$origin/" || die "copying the template failed"
  cd "$repo" || die "cd failed"
  git remote set-url origin "$origin" || die "setting the origin URL failed"
  # The copied files have other inodes and times than the index says.
  git update-index -q --refresh || die "refreshing the index failed"
  head=$TEMPLATE_HEAD
  stub=$(scratch_dir)
  write_stub "$stub"
  jq -nc --arg head "$head" '{number: 7, title: "fix: a thing", body: "## Summary\n\nDoes a thing.\n\nCloses #1\nfixes #2\nCloses other/repo#3\n\n## Test plan\n\nnone",
    isDraft: false, state: "OPEN", baseRefName: "release/0.22.2", headRefName: "fix/a-thing", headRefOid: $head,
    mergeable: "MERGEABLE", reviewDecision: "",
    commits: [{messageBody: "Co-Authored-By: Claude <c@x>\nco-authored-by: Claude <c@x>"}, {messageBody: "Co-Authored-By: Pat <p@x>"}]}' > "$stub/pr.json"
  echo "[$(review 1 MEMBER COMMENTED "$head" "$(review_body true)")]" > "$stub/reviews.json"
  echo '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"pass"},{"name":"Docs","bucket":"skipping"}]' > "$stub/checks.json"
}

# set_pr JQ — edit pr.json.
set_pr() { jq -c "$1" "$stub/pr.json" > "$stub/pr.new" && mv "$stub/pr.new" "$stub/pr.json"; }

# A deliberate refusal ends in a `FLOW_STOP: not merged: ...` last stderr line (#3611, #3747), so
# the run ends stopped; an error has no such line and the run stays failed.
assert_stop_marker() {
  local last
  last=$(printf '%s\n' "$STDERR" | awk 'NF { l = $0 } END { print l }')
  case "$last" in
    "FLOW_STOP: not merged: "*) ;;
    *) fail "last stderr line is not a FLOW_STOP marker; stderr: $STDERR" ;;
  esac
}
assert_no_stop_marker() {
  case "$STDERR" in
    *"FLOW_STOP:"*) fail "stderr has a FLOW_STOP marker for an error; stderr: $STDERR" ;;
  esac
}

run_ready() {
  run_script check-pr-ready.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" GH_RETRY_DELAYS=0 CONFIRM=false SIGNED_OFF=false AUTO_REREVIEW=false WAIT_FOR_CHECKS=true EMPTY_CHECKS_INTERVAL=0 "$@"
}

# review_head — push feature and make its HEAD the PR head with an All Clear review.
review_head() {
  head=$(git rev-parse HEAD)
  git push -q origin feature
  set_pr ".headRefOid = \"$head\""
  echo "[$(review 1 MEMBER COMMENTED "$head" "$(review_body true)")]" > "$stub/reviews.json"
}

# base_commit PATH — commit PATH on the PR's base and push it; ends on feature.
base_commit() {
  git checkout -q main && commit_file "$repo" "$1" base "base: $1" && git push -q origin main:release/0.22.2 && git checkout -q feature
}

# base_pipeline_toml TEXT — commit .conductor/pipeline.toml on the PR's base, merge it into
# feature and review the new head, so the branch contains its base.
base_pipeline_toml() {
  git checkout -q main && commit_file "$repo" .conductor/pipeline.toml "$1" "base: pipeline.toml" \
    && git push -q origin main:release/0.22.2 && git checkout -q feature \
    && git merge -q --no-edit main >/dev/null || die "base_pipeline_toml failed"
  review_head
}

# pr_pipeline_toml TEXT — commit .conductor/pipeline.toml on feature only, as the PR head.
pr_pipeline_toml() { commit_file "$repo" .conductor/pipeline.toml "$1" "pr: pipeline.toml"; review_head; }

# The setting of a repo whose PRs run no CI (#3812).
NO_CI_TOML='[ci]
pr_checks = false'

# no_checks MESSAGE — every `gh pr checks` answers MESSAGE, with no JSON and exit 1.
no_checks() { : > "$stub/checks.json"; echo 1 > "$stub/checks.rc"; echo "$1" > "$stub/checks.err"; }

assert_no_sleep() { assert_eq "" "$(cat "$stub/slept" 2>/dev/null)" "sleeps"; }

assert_slept() { [ -s "$stub/slept" ] || fail "expected a wait, but nothing slept; stderr: $STDERR"; }

assert_nothing_merged() {
  assert_eq "$head" "$(git rev-parse HEAD)" "local head unchanged"
  assert_eq "$head" "$(git -C "$origin" rev-parse feature)" "origin feature ref"
}

WITHHELD=$'## Conductor Review Swarm — All Clear\n\n> [!WARNING]\n> **This PR changes the review pipeline that reviewed it.** x\n\n<!-- conductor-review -->'

# new_commit_case — new_case plus one non-merge commit (FILE) after the All Clear review.
new_commit_case() { # [FILE]
  new_case
  commit_file "$repo" "${1:-fix.txt}" fix "a follow-up fix" && git push -q origin feature
  fix=$(git rev-parse HEAD)
  set_pr ".headRefOid = \"$fix\""
}

# Sign-off findings (removed or flipped tests, #3986) on two test files.
BF_SO='{"reviewer":"Test Coverage","file":"Tests/UI/LoginUITests.swift","line":12,"severity":"critical","sign_off":true,"message":"removed test testLogin"}'

BF_SO2='{"reviewer":"Test Coverage","file":"Tests/UI/SignupUITests.swift","line":4,"severity":"critical","sign_off":true,"message":"removed test testSignup"}'

SO_BLOCKING="blocking: Test Coverage Tests/UI/LoginUITests.swift:12"

# pr_comment LOGIN TYPE ASSOC AT BODY [ID] — one PR (issue) comment, for comments.json.
pr_comment() {
  jq -nc --arg login "$1" --arg type "$2" --arg assoc "$3" --arg at "$4" --arg body "$5" --argjson id "${6:-101}" \
    '{id: $id, html_url: "https://github.com/o/r/pull/7#issuecomment-\($id)", user: {login: $login, type: $type},
      author_association: $assoc, created_at: $at, body: $body}'
}

# A reply after the review (blocked_review's default time is 2026-01-02T00:00:00Z).
SO_AFTER=2026-01-02T01:00:00Z

# sign_off_case [FINDINGS_JSON] — new_case with the head's review blocked by sign-off findings.
sign_off_case() {
  new_case
  echo "[$(blocked_review "$head" "${1:-[$BF_SO]}")]" > "$stub/reviews.json"
}

# so_refused DESCRIPTION — the refusal a review that isn't All Clear gets today.
so_refused() {
  [ "$EXIT" = 1 ] || fail "$1: expected a refusal, exit $EXIT; stdout: $STDOUT"
  case "$STDERR" in *"not All Clear"*"$SO_BLOCKING"*) ;; *) fail "$1: not the not-All-Clear refusal; stderr: $STDERR" ;; esac
  assert_stop_marker
}

# run_recheck STEP [ENV=VAL...] — run check-pr-ready.sh with the env STEP has in prepare-merge.wf.
# The inputs take their defaults, and {{post_conflict}} is as without a conflict; the ticket and the run ID have no value in a fixture. The extra
# values override them.
run_recheck() {
  local step="$1" wf="$REPO_ROOT/.conductor/workflows/prepare-merge.wf" env_line pair name value
  local args=()
  shift
  STDOUT="" STDERR="" EXIT=""
  env_line=$(awk -v s="$step" '$0 ~ "script " s " \\{" { p = 1 } p && /env *=/ { print; exit } p && /^ *\}$/ { exit }' "$wf")
  [ -n "$env_line" ] || { fail "$wf: no env for $step"; return; }
  while IFS= read -r pair; do
    name="${pair%% =*}"
    value="${pair#*\"}"
    value="${value%\"}"
    case "$name" in TICKET_SOURCE_ID | WORKFLOW_RUN_ID) continue ;; esac
    case "$value" in
      "{{confirm}}" | "{{sign_off}}" | "{{ask_sign_off}}" | "{{dry_run}}" | "{{post_conflict}}") value=false ;;
      *"{{"*) fail "$wf: $step has no fixture value for $name = $value" ;;
    esac
    args+=("$name=$value")
  done < <(printf '%s\n' "$env_line" | grep -oE '[A-Z_]+ = "[^"]*"')
  [ "${#args[@]}" -gt 0 ] || { fail "$wf: could not read the env of $step"; return; }
  run_ready "${args[@]}" "$@"
}

assert_last_stderr() { # LINE
  assert_eq "$1" "$(printf '%s\n' "$STDERR" | awk 'NF { l = $0 } END { print l }')" "last stderr line"
}

# --- conductor's database: who approved what at which gate (#4126) ---

ACCEPTED_AT=2026-01-02T01:00:00Z
# case_database — a database of the case's own (conductor_home, in lib.sh) with run 01VM, which asks.
case_database() { conductor_home; db_run 01VM prepare-merge; }

# so_accept SHA FINDINGS_JSON [REVIEW_ID] — devin approved these findings at an iterate-pr review stop
# at SHA, and that was posted on the PR. A second call for SHA replaces the first.
so_accept() {
  local run="stop-${1:0:12}"
  sql "DELETE FROM workflow_run_steps WHERE workflow_run_id = '$run'; DELETE FROM workflow_runs WHERE id = '$run';"
  db_run "$run" iterate-pr
  db_step "$run-1" "$run" review-stop 1 '["stop_for_review"]' "$(jq -nc --argjson f "$2" --arg sha "$1" --arg id "${3:-1}" '
    ($f | map({reviewer, file, line, severity, message})) as $all
    | {markers: ["stop_for_review"], context: "c", review_stop_pr: "7", review_stop_head: $sha, review_stop_review_id: $id,
       review_stop_incomplete: "false", review_stop_findings: $all, review_stop_sign_offs: []}')"
  db_step "$run-2" "$run" human_approval 2 '[]' '{}' gate
  db_answer "$run-2" "$ACCEPTED_AT"
  db_step "$run-3" "$run" record-review-acceptance 3 '["acceptance_recorded"]' '{}'
  sql "UPDATE workflow_run_steps SET started_at = '$ACCEPTED_AT' WHERE id = '$run-3';"
}
# so_not_posted SHA — that approval never got onto the PR.
so_not_posted() { sql "DELETE FROM workflow_run_steps WHERE id = 'stop-${1:0:12}-3';"; }
# so_not_approved SHA — nobody approved that review stop.
so_not_approved() { db_answer "stop-${1:0:12}-2"; }
# break_database — make the case's database unreadable.
break_database() { echo "not a database" > "$DB_HOME/conductor.db"; }

# The values that let a recheck (run_recheck) or a plain run read the case's database.
db_env() { DB_ENV=(CONDUCTOR_HOME="$DB_HOME" CONDUCTOR_DB_PATH="$DB_HOME/conductor.db" WORKFLOW_RUN_ID=01VM); }
so_env() { db_env; SO_ENV=(ASK_SIGN_OFF=true "${DB_ENV[@]}"); }

run_so() { so_env; run_ready "${SO_ENV[@]}" "$@"; }

# assert_asks COUNT — the check passed and leaves COUNT findings to the gate.
assert_asks() {
  assert_exit 0
  assert_jq "(.sign_off_findings | fromjson | length) == $1"
}

PIPELINE_FILE=.conductor/agents/review-foo.md

# withheld_review [BODY] — make feature's HEAD the PR head, with a withheld review on it.
withheld_review() {
  review_head
  echo "[$(review 1 MEMBER COMMENTED "$head" "${1:-$WITHHELD}")]" > "$stub/reviews.json"
}

# withheld_case — new_case whose PR changes a review-pipeline file, with a withheld review.
withheld_case() {
  new_case
  set_pr '.url = "https://github.com/o/r/pull/7"'
  commit_file "$repo" "$PIPELINE_FILE" ours "feature: reviewer"
  withheld_review
}

# resolved_case FILE TEXT — a signed-off head ($signed), then a merge of the base that conflicts in
# FILE and gets TEXT there, with a withheld review on the merge.
resolved_case() {
  withheld_case
  commit_file "$repo" "$1" "mine" "feature: $1"
  signed=$(git rev-parse HEAD)
  base_commit "$1"
  git fetch -q origin
  git merge -q --no-commit "origin/release/0.22.2" >/dev/null 2>&1
  printf '%s\n' "$2" > "$1"
  git add -A && git commit -q --no-edit
  withheld_review
}

# On a fake clock (#4224): each poll's `sleep` moves it on by POLL_INTERVAL, so with the default of 1
# poll k runs at second k, and EMPTY_GRACE and WAIT_TIMEOUT count polls, not real time.
run_wait() { # [ENV=VAL...]
  echo 0 > "$stub/clock"
  run_script wait-for-pr-checks.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" GH_RETRY_DELAYS=0 \
    FAKE_CLOCK="$stub/clock" PR_NUMBER=7 POLL_INTERVAL=1 WAIT_TIMEOUT=5 EMPTY_GRACE=1 "$@"
}

# seq N JSON [RC] — checks.seq/N
seq() { mkdir -p "$stub/checks.seq"; echo "$2" > "$stub/checks.seq/$1"; [ -n "${3:-}" ] && echo "$3" > "$stub/checks.seq/$1.rc"; return 0; }

ALL_PASS='[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"pass"}]'

OK_REPORT='{"verified":true,"issues":[1],"criteria":[{"criterion":"it works","status":"pass","evidence":"ran a|b\nline two"}],"checks":[{"command":"conductor x","result":"pass","excerpt":"ok"}],"run_ids":["01ABC"],"summary":"all good"}'

BAD_REPORT='{"verified":false,"issues":[1],"criteria":[{"criterion":"it works","status":"fail","evidence":"no"}],"summary":"it does not work"}'

# Two kinds of criterion can't be verified by the agent (#3778): after_merge is only reported,
# needs_person opens the gate (merge-gate.sh, below).
criterion() { # STATUS [CRITERION] [EVIDENCE]
  jq -nc --arg s "$1" --arg c "${2:-criterion $1}" --arg e "${3:-evidence $1}" '{criterion: $c, status: $s, evidence: $e}'
}

report() { # CRITERION_JSON... — a verified report with these criteria
  printf '%s\n' "$@" | jq -sc '{verified: true, issues: [1], criteria: ., checks: [], run_ids: [], summary: "ok"}'
}

assert_comment_has() { grep -qF -- "$1" "$stub/comment" || fail "the comment lacks [$1]: $(cat "$stub/comment")"; }

assert_comment_lacks() { if grep -qF -- "$1" "$stub/comment"; then fail "the comment has [$1]: $(cat "$stub/comment")"; fi; }

# contexts REPORT... — prior_contexts with a verify-acceptance entry per report, then the
# entries of the steps between it and the gate.
contexts() {
  printf '%s\n' "$@" | jq -sc '
    [ {step: "check-pr-ready", iteration: 0, context: "ready", markers: ["pr_ready"], structured_output: null} ]
    + [ .[] | {step: "verify-acceptance", iteration: 0, context: "VERIFIED", markers: ["verified"], structured_output: tojson} ]
    + [ {step: "post-verification", iteration: 0, context: "posted", markers: ["verified"], structured_output: null},
        {step: "refresh-summary", iteration: 0, context: "c", markers: [], structured_output: "{\"summary\":\"s\"}"} ]'
}

run_gate() { # CONTEXTS [ENV=VAL...]
  local ctx="$1"
  shift
  run_script merge-gate.sh CONFIRM=false PR_NUMBER=7 PRIOR_CONTEXTS="$ctx" "$@"
}

gate_prompt() { flow_output | jq -r '.merge_gate_prompt'; }

assert_prompt_has() { case "$(gate_prompt)" in *"$1"*) ;; *) fail "the prompt lacks [$1]: $(gate_prompt)" ;; esac; }

assert_prompt_lacks() { case "$(gate_prompt)" in *"$1"*) fail "the prompt has [$1]: $(gate_prompt)" ;; esac; }

GF1='{"reviewer":"Test Coverage","file":"Tests/UI/LoginUITests.swift","line":12,"severity":"critical","message":"removed test testLogin","earlier":null}'

# answer_conductor — the stub conductor of run_answer, so that no case runs a real one against the
# developer's database: `pipeline accepted-tests` prints $stub/tests.json (default: no tests), or fails with
# the text of $stub/tests_fail; `pipeline pr-body` prints "new body". Calls go to answer.calls.
answer_conductor() {
  ln -sf "$SHARED_STUBS/answer-conductor" "$stub/bin/answer-conductor" || die "linking answer-conductor failed"
}

run_answer() { # DECISION NOTE [ENV=VAL...]
  local decision="$1" note="$2"
  shift 2
  [ -x "$stub/bin/answer-conductor" ] || answer_conductor
  run_script record-gate-answer.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" GH_RETRY_DELAYS=0 \
    DECISION="$decision" NOTE="$note" PR_NUMBER=7 HEAD_SHA="$head" WORKFLOW_RUN_ID=01RUN \
    VERIFY_CONFIG_CONDUCTOR="$stub/bin/answer-conductor" "$@"
}

assert_commented() { assert_eq "$1" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"; }

BASE=release/0.22.2

# sync_case — new_case after a gate: the PR's branch is called feature on origin too, and
# both sides have a file to conflict in.
sync_case() {
  new_case
  set_pr '.headRefName = "feature"'
  commit_file "$repo" shared.txt ours "feature: shared"
  review_head
}

run_sync() { # [ENV=VAL...]
  run_script sync-base.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" GH_RETRY_DELAYS=0 GIT_PUSH_RETRY_DELAYS= \
    HEAD_SHA="$head" PR_NUMBER=7 BASE_BRANCH="$BASE" ASKED=true BASE_DEFERRED=false "$@"
}

# merge_base [TEXT] — merge origin's base into feature; with TEXT, shared.txt gets it, which
# resolves a conflict there or edits the merge.
merge_base() {
  git fetch -q origin
  git merge -q --no-commit --no-ff "origin/$BASE" >/dev/null 2>&1
  if [ $# -gt 0 ]; then printf '%s\n' "$1" > shared.txt; fi
  git add -A && git commit -q --no-edit
}

# push_head — push feature as a person would, and make it the PR's head; $head stays the
# verified one.
push_head() { git push -q -f origin feature; set_pr ".headRefOid = \"$(git rev-parse HEAD)\""; }

assert_pushed() { assert_eq "$(git rev-parse HEAD)" "$(git -C "$origin" rev-parse feature)" "pushed head"; }

assert_refused() {
  assert_exit 1
  assert_stop_marker
  case "$STDERR" in *"a person must approve"*) fail "reads as a sign-off request: $STDERR" ;; esac
}

run_merge() {
  run_script squash-merge.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" GH_RETRY_DELAYS=0 \
    PR_NUMBER=7 HEAD_SHA="$head" BASE_BRANCH=release/0.22.2 LINKED_ISSUES="1 2" \
    CLOSE_POLL_INTERVAL=0 CLOSE_POLL_LIMIT=2 "$@"
}

CONFLICT_REASON="PR #7 conflicts with its base release/0.22.2, and GitHub starts no checks until that is resolved (not registered yet: Test)"

run_record() { # [ENV=VAL...]
  run_script record-prepared.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" GH_RETRY_DELAYS=0 \
    PR_NUMBER=7 HEAD_SHA="$head" BASE_BRANCH="$BASE" LINKED_ISSUES="1 2" REQUIRED_CHECKS="Clippy,Test" \
    REVIEW_WITHHELD=false SIGNED_OFF_SHA= ACCEPTED_UNVERIFIED='[]' ASKED_PERSON=true \
    PRIOR_CONTEXTS="$PREPARED_CTX" WORKFLOW_RUN_ID=01RUN "$@"
}

PREPARED_CTX=$(jq -nc --arg out '{"verified":true,"criteria":[{"criterion":"a","status":"pass"},{"criterion":"b","status":"needs_person"}]}' \
  '[{step: "verify-acceptance", markers: [], context: "verified", structured_output: $out}]')
