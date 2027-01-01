#!/usr/bin/env bash
# The `release` workflow's scripts (#3842), against a stub gh and conductor and a scratch origin:
# lib-release-config.sh, check-release-ready.sh, record-release-tested.sh, push-release.sh,
# fetch-release-changes.sh, open-release-pr.sh, release-gate-prompt.sh, record-release-rejection.sh,
# check-release-head.sh, merge-release.sh, confirm-release-merged.sh, stop-release-checks.sh and
# release-done.sh. Then the fixtures under
# fixtures/release/ show that two downstream iOS repos' release processes fit
# the hooks and the [release] settings, and the workflow's order puts the head check before a
# replaceable merge.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

FIXTURES="$TESTS_DIR/fixtures/release"
WORKFLOWS="$REPO_ROOT/.conductor/workflows"

# The stub gh, driven by files in $GH_STUB_DIR:
#   calls            written: every call's arguments, one line each
#   norepo           written: each call (but `repo view`) without --repo
#   milestones.json  `api …/milestones`: one JSON array (default [])
#   check_runs.json  `api …/check-runs`: {"check_runs": [...]} (default none)
#   open_issues.json `issue list --milestone`: one JSON array (default [])
#   against.json     `pr list --base <release> --state open` (default [])
#   release_pr.json  `pr list --head <release> --base main --state open` (default []; `pr create`
#                    writes it from created_pr.json)
#   release_pr_next.json  replaces release_pr.json once that has been served
#   created_pr.json  the PR `pr create` makes: {number, url, headRefOid}
#   created          written: the arguments of `pr create`; created.body its body
#   merged.json      `pr list --state merged --base <release>` (default [])
#   prev_prs.json    `pr list --state merged --base main --search …` (default [])
#   release.json     `release view` (absent: it fails)
#   pr.json          `pr view`: {state, headRefOid, baseRefName, headRefName, mergeCommit}; after
#                    `pr merge`, state MERGED unless merge_no_effect exists
#   pr_next.json     replaces pr.json once that has been served
#   merge            written: the arguments of `pr merge`
#   checks.json      `pr checks --required` (default [])
#   all_checks.json  `pr checks` without --required (default [])
#   comments.json    `api …/issues/N/comments` (default [])
#   rules.contexts   `api repos/R/rules/branches/B`: the contexts its rulesets require, one per
#                    line (default none); classic protection answers 404, not protected (#4269)
#   comment          written: the body of `pr comment`
#   issues/N         the title of issue N
# Any other call fails loudly, so a test can't reach the network.
write_stub() { # DIR
  mkdir -p "$1/bin" "$1/issues"
  cat > "$1/bin/gh" <<'STUB'
#!/usr/bin/env bash
d="${GH_STUB_DIR:?}"
echo "$*" >> "$d/calls"
has_repo=""; base=""; head=""; state=""; search=""; body_file=""; q=""
args=()
while [ $# -gt 0 ]; do
  case "$1" in
    --repo|-R) has_repo=1; shift 2 ;;
    --base) base="$2"; shift 2 ;;
    --head) head="$2"; shift 2 ;;
    --state) state="$2"; shift 2 ;;
    --search) search="$2"; shift 2 ;;
    --body-file) body_file="$2"; shift 2 ;;
    -q|--jq) q="$2"; shift 2 ;;
    *) args+=("$1"); shift ;;
  esac
done
set -- ${args[@]+"${args[@]}"}
# `gh api repos/o/r/...` names the repo in its path (after any --paginate).
api_path="${2:-}"; [ "${api_path#--}" != "$api_path" ] && api_path="${3:-}"
[ -n "$has_repo" ] || [ "$1 $2" = "repo view" ] || { [ "$1" = "api" ] && [ "${api_path#repos/}" != "$api_path" ]; } || echo "$*" >> "$d/norepo"
or() { if [ -f "$d/$1" ]; then cat "$d/$1"; else echo "$2"; fi; }
# next NAME — NAME_next.json, if there, takes the place of the NAME.json just served.
next() { if [ -f "$d/$1.json" ] && [ -f "$d/$1_next.json" ]; then mv "$d/$1_next.json" "$d/$1.json"; fi; }
out() { if [ -n "$q" ]; then jq -r "$q"; else cat; fi; }
case "$1 $2" in
  "repo view")
    case "$*" in *defaultBranchRef*) echo main ;; *) echo "o/r" ;; esac
    exit 0 ;;
  "api --paginate")
    case "$3" in
      *milestones*) or milestones.json '[]' ;;
      *check-runs*) or check_runs.json '{"check_runs": []}' ;;
      *issues/*/comments*) or comments.json '[]' ;;
      *) echo "gh stub: unexpected api call: $*" >&2; exit 1 ;;
    esac
    exit 0 ;;
  "api repos/"*)
    case "$2" in
      */protection/required_status_checks) echo "gh: Branch not protected (HTTP 404)" >&2; exit 1 ;;
      */rules/branches/*) [ ! -f "$d/rules.contexts" ] || cat "$d/rules.contexts"; exit 0 ;;
    esac ;;
  "issue list") or open_issues.json '[]'; exit 0 ;;
  "issue view") cat "$d/issues/$3" 2>/dev/null || echo "Issue $3"; exit 0 ;;
  "pr list")
    if [ "$state" = merged ] && [ -n "$search" ]; then or prev_prs.json '[]'
    elif [ "$state" = merged ]; then or merged.json '[]'
    elif [ -n "$head" ]; then or release_pr.json '[]'; next release_pr
    else or against.json '[]'
    fi
    exit 0 ;;
  "release view") [ -f "$d/release.json" ] || { echo "release not found" >&2; exit 1; }; cat "$d/release.json"; exit 0 ;;
  "pr create")
    echo "$* base=$base head=$head" > "$d/created"
    cp "$body_file" "$d/created.body"
    jq -c '[.]' "$d/created_pr.json" > "$d/release_pr.json"
    jq -r '.url' "$d/created_pr.json"
    exit 0 ;;
  "pr view")
    if [ -f "$d/merge" ] && [ ! -f "$d/merge_no_effect" ]; then
      jq -c '.state = "MERGED" | .mergeCommit = {oid: "feedface00000000000000000000000000000000"}' "$d/pr.json" | out
    else
      out < "$d/pr.json"
    fi
    next pr
    exit 0 ;;
  "pr merge") echo "$*" > "$d/merge"; exit 0 ;;
  "pr checks")
    case " $* " in *" --required "*) or checks.json '[]' ;; *) or all_checks.json '[]' ;; esac
    exit 0 ;;
  "pr comment") cp "$body_file" "$d/comment"; exit 0 ;;
esac
echo "gh stub: unexpected call: $*" >&2
exit 1
STUB
  # conductor queue status --json: queue.json (default no items); queue_fail makes it fail;
  # queue_warn is a warning printed on stderr first. conductor tickets sync: written to
  # conductor_calls; tickets_sync_fail makes it fail.
  cat > "$1/bin/conductor" <<'STUB'
#!/usr/bin/env bash
d="${GH_STUB_DIR:?}"
if [ "${1:-} ${2:-}" = "tickets sync" ]; then
  echo "$*" >> "$d/conductor_calls"
  [ -f "$d/tickets_sync_fail" ] && { echo "gh: HTTP 502" >&2; exit 1; }
  exit 0
fi
if [ "$*" = "queue status --json" ]; then
  [ -f "$d/queue_warn" ] && cat "$d/queue_warn" >&2
  [ -f "$d/queue_fail" ] && { echo "no database" >&2; exit 1; }
  if [ -f "$d/queue.json" ]; then cat "$d/queue.json"; else echo '{"runner": {}, "items": []}'; fi
  exit 0
fi
echo "conductor stub: unexpected call: $*" >&2
exit 1
STUB
  chmod +x "$1/bin/gh" "$1/bin/conductor"
}

# new_release BRANCH [PIPELINE_TOML] — a scratch origin with main and BRANCH (one commit ahead,
# with PIPELINE_TOML as .conductor/pipeline.toml when given), a worktree clone on
# chore/<branch> cut from it, and a stub dir. Sets ORIGIN, WT, STUB; cds into WT.
new_release() {
  local seed
  ORIGIN="$(scratch_dir)/origin.git"
  git init -q --bare "$ORIGIN" || die "git init --bare failed"
  seed=$(scratch_repo)
  commit_file "$seed" README.md "hello" "init"
  git -C "$seed" remote add origin "$ORIGIN"
  git -C "$seed" push -q origin main 2>/dev/null || die "push main failed"
  git -C "$seed" checkout -q -b "$1"
  if [ -n "${2:-}" ]; then
    mkdir -p "$seed/.conductor"
    cp "$2" "$seed/.conductor/pipeline.toml"
  fi
  commit_file "$seed" feature.txt "feature" "feat: a change (#12)"
  git -C "$seed" push -q origin "$1" 2>/dev/null || die "push $1 failed"
  WT=$(scratch_dir)
  git clone -q "$ORIGIN" "$WT" 2>/dev/null || die "clone failed"
  git -C "$WT" config commit.gpgsign false
  git -C "$WT" checkout -q -b "chore/${1//\//-}" "origin/$1"
  STUB=$(scratch_dir)
  write_stub "$STUB"
  echo '[{"title": "'"${1#release/}"'", "state": "open"}]' > "$STUB/milestones.json"
  cd "$WT" || die "cd failed"
}

# push_to_origin BRANCH FILE MSG — a commit on origin's BRANCH made from another clone.
push_to_origin() {
  local c
  c=$(scratch_dir)
  git clone -q -b "$1" "$ORIGIN" "$c" 2>/dev/null || die "clone failed"
  commit_file "$c" "$2" "$3" "$3"
  git -C "$c" push -q origin "$1" 2>/dev/null || die "push failed"
}

ready() { # [ENV=VAL...] — later values win
  run_script check-release-ready.sh PATH="$STUB/bin:$PATH" GH_STUB_DIR="$STUB" BASE_BRANCH=release/1.2.3 VERSION= \
    DRY_RUN=false CI_WAIT_TIMEOUT=0 POLL_INTERVAL=0 REPO_SLUG=app "$@"
}

# ---------------------------------------------------------------- lib-release-config.sh

case_begin "lib-release-config: defaults without a pipeline.toml"
new_release release/1.2.3
out=$(source "$SCRIPTS/lib-path.sh"; source "$SCRIPTS/lib-release-config.sh"
      release_config_load release/1.2.3 && printf '%s|%s|%s|%s' "$RC_MILESTONE" "$RC_MERGE_METHOD" "$RC_CHECK_BEFORE_MERGE" "$RC_AFTER_MERGE")
assert_eq "{version}|rebase||" "$out" "defaults"
out=$(source "$SCRIPTS/lib-path.sh"; source "$SCRIPTS/lib-release-config.sh"
      release_config_load release/1.2.3 && printf '%s' "$RC_TAG")
assert_eq "v{version}" "$out" "the default tag"

case_begin "lib-release-config: values from the release branch, comments and a multi-line array"
toml=$(scratch_dir)/pipeline.toml
cat > "$toml" <<'EOF'
base = "0.32.0"
[ci]
runs_on_prs = false
[release]
milestone = "v{version}"   # a comment
merge_method = 'squash'
check_before_merge = "Check the \"build\""
after_merge = [
  "one",   # first
  'two',
]
tag = "runkon-flow-v{version}"
EOF
new_release release/1.2.3 "$toml"
out=$(source "$SCRIPTS/lib-path.sh"; source "$SCRIPTS/lib-release-config.sh"
      release_config_load release/1.2.3 && printf '%s|%s|%s|%s' "$RC_MILESTONE" "$RC_MERGE_METHOD" "$RC_CHECK_BEFORE_MERGE" "$RC_AFTER_MERGE")
assert_eq 'v{version}|squash|Check the "build"|one
two' "$out" "settings"
out=$(source "$SCRIPTS/lib-path.sh"; source "$SCRIPTS/lib-release-config.sh"
      release_config_load release/1.2.3 && printf '%s' "$RC_TAG")
assert_eq "runkon-flow-v{version}" "$out" "the tag"

case_begin "lib-release-config: a bad merge_method, an unknown key and a non-array after_merge are refused"
printf '[release]\nmerge_method = "fast-forward"\nmilestones = "x"\nafter_merge = "one"\n' > "$toml"
new_release release/1.2.3 "$toml"
out=$(source "$SCRIPTS/lib-path.sh"; source "$SCRIPTS/lib-release-config.sh"
      release_config_load release/1.2.3 || printf 'refused: %s' "$RC_ERROR")
case "$out" in
  refused:*fast-forward*) ;;
  *) fail "merge_method not refused: $out" ;;
esac
case "$out" in *"unknown key \`milestones\`"*) ;; *) fail "unknown key not named: $out" ;; esac
case "$out" in *"\`after_merge\` must be an array"*) ;; *) fail "after_merge not refused: $out" ;; esac

case_begin "lib-release-config: a tag without {version} is refused, naming the key"
printf '[release]\ntag = "runkon-flow"\n' > "$toml"
new_release release/1.2.3 "$toml"
out=$(source "$SCRIPTS/lib-path.sh"; source "$SCRIPTS/lib-release-config.sh"
      release_config_load release/1.2.3 || printf 'refused: %s' "$RC_ERROR")
case "$out" in
  refused:*"\`tag\` must contain {version}"*runkon-flow*) ;;
  *) fail "tag without {version} not refused: $out" ;;
esac

case_begin "lib-release-config: deletes_branch defaults to true, reads false, and refuses a string (#4783)"
new_release release/1.2.3
out=$(source "$SCRIPTS/lib-path.sh"; source "$SCRIPTS/lib-release-config.sh"
      release_config_load release/1.2.3 && printf '%s' "$RC_DELETES_BRANCH")
assert_eq "true" "$out" "the default deletes_branch"
printf '[release]\ndeletes_branch = false   # keep them\n' > "$toml"
new_release release/1.2.3 "$toml"
out=$(source "$SCRIPTS/lib-path.sh"; source "$SCRIPTS/lib-release-config.sh"
      release_config_load release/1.2.3 && printf '%s' "$RC_DELETES_BRANCH")
assert_eq "false" "$out" "deletes_branch = false"
for bad in '"no"' '"true"' 'yes'; do
  printf '[release]\ndeletes_branch = %s\n' "$bad" > "$toml"
  new_release release/1.2.3 "$toml"
  out=$(source "$SCRIPTS/lib-path.sh"; source "$SCRIPTS/lib-release-config.sh"
        release_config_load release/1.2.3 || printf 'refused: %s' "$RC_ERROR")
  case "$out" in
    refused:*"\`deletes_branch\` must be true or false"*) ;;
    *) fail "deletes_branch = $bad not refused: $out" ;;
  esac
done

case_begin "check-release-ready: a bad [release] setting refuses the run"
ready
assert_exit 1
assert_stderr_contains "FLOW_STOP: release not ready: [release] in .conductor/pipeline.toml"

# ---------------------------------------------------------------- check-release-ready.sh

case_begin "check-release-ready: a ready branch exports the release values"
new_release release/1.2.3
ready
assert_exit 0
assert_no_markers
assert_jq '.release_version == "1.2.3" and .release_branch == "release/1.2.3" and .release_default_branch == "main"'
assert_jq '.release_repo == "o/r" and .release_milestone == "1.2.3" and .release_merge_method == "rebase"'
assert_jq ".release_start_sha == \"$(git -C "$ORIGIN" rev-parse release/1.2.3)\""
assert_jq '.release_pr_number == "" and .release_after_merge == "" and .release_check_before_merge == ""'
assert_jq '.release_deletes_branch == "true"'
[ ! -f "$STUB/norepo" ] || fail "gh calls without --repo: $(cat "$STUB/norepo")"

case_begin "check-release-ready: open milestone issues refuse, listed"
new_release release/1.2.3
echo '[{"number": 5, "title": "Fix the thing"}, {"number": 7, "title": "Docs"}]' > "$STUB/open_issues.json"
ready
assert_exit 1
assert_stderr_contains "FLOW_STOP: release not ready: milestone 1.2.3 has 2 open issue(s): #5 Fix the thing, #7 Docs"

case_begin "check-release-ready: a missing milestone refuses"
new_release release/1.2.3
echo '[{"title": "1.2.2"}]' > "$STUB/milestones.json"
ready
assert_exit 1
assert_stderr_contains "there is no milestone titled '1.2.3'"

case_begin "check-release-ready: milestone = \"\" skips the milestone check"
printf 'base = "0.32.0"\n[release]\nmilestone = ""\n' > "$toml"
new_release release/1.2.3 "$toml"
echo '[]' > "$STUB/milestones.json"
ready
assert_exit 0
assert_jq '.release_milestone == ""'
grep -e milestone "$STUB/calls" >/dev/null && fail "the milestone was looked up: $(cat "$STUB/calls")"

case_begin "check-release-ready: a PR open against the release branch refuses"
new_release release/1.2.3
echo '[{"number": 40, "title": "feat: late"}]' > "$STUB/against.json"
ready
assert_exit 1
assert_stderr_contains "PRs are open against release/1.2.3: #40 feat: late"

case_begin "check-release-ready: a release branch that lacks the default branch refuses"
new_release release/1.2.3
push_to_origin main hotfix.txt "fix: hotfix"
ready
assert_exit 1
assert_stderr_contains "release/1.2.3 lacks 1 commit(s) of main; merge main into it first"

case_begin "check-release-ready: a failing check on the branch refuses; a running one is waited for, then refuses"
new_release release/1.2.3
echo '{"check_runs": [{"name": "Test", "status": "completed", "conclusion": "failure"}, {"name": "Format", "status": "completed", "conclusion": "success"}]}' > "$STUB/check_runs.json"
ready
assert_exit 1
assert_stderr_contains "checks failing on release/1.2.3"
assert_stderr_contains ": Test"
echo '{"check_runs": [{"name": "Test", "status": "in_progress", "conclusion": null}]}' > "$STUB/check_runs.json"
ready
assert_exit 1
assert_stderr_contains "checks still running on release/1.2.3"

case_begin "check-release-ready: green checks pass, no checks is a note"
new_release release/1.2.3
echo '{"check_runs": [{"name": "Test", "status": "completed", "conclusion": "success"}, {"name": "Lint", "status": "completed", "conclusion": "skipped"}]}' > "$STUB/check_runs.json"
ready
assert_exit 0
assert_context_contains "checks passed on release/1.2.3"
rm "$STUB/check_runs.json"
ready
assert_exit 0
assert_context_contains "no checks reported on release/1.2.3"

case_begin "check-release-ready: other repos' and other bases' queue work passes; this repo's on the release branch refuses"
new_release release/1.2.3
queue_item() { # REPO TICKET BASE STATE
  printf '{"repo": "%s", "ticket": "%s", "base_branch": "%s", "state": "%s"}' "$1" "$2" "$3" "$4"
}
queue_with() { # ITEM... — in_flight true, so only the items can decide
  local items; items=$(IFS=,; echo "$*")
  echo "{\"in_flight\": true, \"runner\": {\"pause\": null}, \"items\": [${items}]}" > "$STUB/queue.json"
}
queue_with "$(queue_item web 3 release/1.2.3 running)" "$(queue_item api 4 main merging)" \
  "$(queue_item api 5 release/1.2.3 approved)"
ready
assert_exit 0
queue_with "$(queue_item app 7 main running)" "$(queue_item app 6 release/1.2.2 merging)"
ready
assert_exit 0
for state in running merging approved pending; do
  queue_with "$(queue_item web 3 release/1.2.3 running)" "$(queue_item app 9 release/1.2.3 "$state")"
  ready
  assert_exit 1
  assert_stderr_contains "the milestone queue still has app#9 (${state}) on release/1.2.3 of app"
  assert_stderr_contains "conductor queue remove"
  case "$STDERR" in *"web#3"*) fail "another repo's item is named: $STDERR" ;; esac
done
for state in merged closed cancelled; do
  queue_with "$(queue_item app 9 release/1.2.3 "$state")"
  ready
  assert_exit 0
done
# An item without a base_branch (an older status) counts as on the release branch.
echo '{"items": [{"repo": "app", "ticket": "9", "state": "running"}, {"repo": "app", "ticket": "8", "state": "parked"}]}' > "$STUB/queue.json"
ready
assert_exit 1
assert_stderr_contains "the milestone queue still has app#9 (running), app#8 (parked) on release/1.2.3 of app"
# No REPO_SLUG (an older caller): any repo's item on the release branch refuses.
queue_with "$(queue_item web 3 release/1.2.3 running)" "$(queue_item api 4 main merging)"
ready REPO_SLUG=
assert_exit 1
assert_stderr_contains "the milestone queue still has web#3 (running) on release/1.2.3;"
case "$STDERR" in *"api#4"*) fail "another base's item is named: $STDERR" ;; esac

case_begin "check-release-ready: a conductor warning on stderr doesn't stop a release with no unmerged queue item (#4379)"
new_release release/1.2.3
QUEUE_WARNING="WARN config.toml: unused section [web.push]"
echo "$QUEUE_WARNING" > "$STUB/queue_warn"
queue_with "$(queue_item app 9 release/1.2.3 merged)" "$(queue_item web 3 release/1.2.3 running)"
ready
assert_exit 0
assert_jq '.release_version == "1.2.3"'

case_begin "check-release-ready: with a conductor warning, an unmerged queue item still refuses and only it is named (#4379)"
new_release release/1.2.3
echo "$QUEUE_WARNING" > "$STUB/queue_warn"
queue_with "$(queue_item app 9 release/1.2.3 running)"
ready
assert_exit 1
assert_stderr_contains "the milestone queue still has app#9 (running) on release/1.2.3 of app"
case "$STDERR" in *"web.push"*) fail "the warning is part of the refusal: $STDERR" ;; esac

case_begin "check-release-ready: a failing queue status refuses with its stderr"
new_release release/1.2.3
touch "$STUB/queue_fail"
ready
assert_exit 1
assert_stderr_contains "could not read the milestone queue (conductor queue status --json: no database)"

case_begin "check-release-ready: a queue status that isn't JSON refuses as not parsed, with its stderr"
new_release release/1.2.3
echo 'not json' > "$STUB/queue.json"
ready
assert_exit 1
assert_stderr_contains "could not read the milestone queue (conductor queue status --json gave output jq could not parse: "
case "$STDERR" in *"its stderr"*) fail "an empty stderr is quoted: $STDERR" ;; esac
echo "$QUEUE_WARNING" > "$STUB/queue_warn"
ready
assert_exit 1
assert_stderr_contains "gave output jq could not parse: "
assert_stderr_contains "; its stderr: ${QUEUE_WARNING})"

case_begin "check-release-ready: a blank queue status refuses instead of counting as an empty queue (#4379)"
new_release release/1.2.3
echo > "$STUB/queue.json"
ready
assert_exit 1
assert_stderr_contains "could not read the milestone queue (conductor queue status --json gave no output on stdout)"
echo "$QUEUE_WARNING" > "$STUB/queue_warn"
ready
assert_exit 1
assert_stderr_contains "gave no output on stdout; its stderr: ${QUEUE_WARNING})"

case_begin "check-release-ready: a version that doesn't match the branch, or a branch that isn't a release branch, refuses"
new_release release/1.2.3
ready VERSION=1.2.4
assert_exit 1
assert_stderr_contains "the version input 1.2.4 doesn't match the release branch release/1.2.3"
ready BASE_BRANCH=main
assert_exit 1
assert_stderr_contains "not a release/<version> branch"
ready VERSION=1.2.3
assert_exit 0

case_begin "check-release-ready: a pre-release branch is accepted, its suffix kept (#4294)"
for v in 0.24.0-alpha 1.2.3-rc.1 1.2; do
  new_release "release/$v"
  ready BASE_BRANCH="release/$v"
  assert_exit 0
  assert_jq ".release_version == \"$v\" and .release_branch == \"release/$v\" and .release_milestone == \"$v\""
done
new_release release/0.24.0-alpha
ready BASE_BRANCH=release/0.24.0-alpha VERSION=0.24.0-alpha
assert_exit 0
ready BASE_BRANCH=release/0.24.0-alpha VERSION=0.24.0
assert_exit 1
assert_stderr_contains "the version input 0.24.0 doesn't match the release branch release/0.24.0-alpha"

case_begin "check-release-ready: an empty suffix, build metadata or no version refuses (#4294)"
new_release release/1.2.3
for b in release/0.24.0- release/0.24.0+build release/alpha; do
  ready BASE_BRANCH="$b"
  assert_exit 1
  assert_stderr_contains "the release branch '$b' doesn't end in a version (X.Y, X.Y.Z or X.Y.Z-<pre-release>)"
done

case_begin "check-release-ready: every reason is reported at once"
new_release release/1.2.3
echo '[{"number": 5, "title": "Open"}]' > "$STUB/open_issues.json"
echo '[{"number": 40, "title": "Late"}]' > "$STUB/against.json"
echo '{"items": [{"repo": "app", "ticket": "9", "base_branch": "release/1.2.3", "state": "merging"}]}' > "$STUB/queue.json"
ready
assert_exit 1
assert_stderr_contains "the milestone queue still has app#9 (merging) on release/1.2.3 of app"
assert_stderr_contains "milestone 1.2.3 has 1 open issue(s)"
assert_stderr_contains "PRs are open against release/1.2.3: #40 Late"

case_begin "check-release-ready: an open release PR raises release_pr_open"
new_release release/1.2.3
echo '[{"number": 77, "url": "https://github.com/o/r/pull/77"}]' > "$STUB/release_pr.json"
ready
assert_exit 0
assert_marker release_pr_open
assert_jq '.release_pr_number == "77" and .release_pr_url == "https://github.com/o/r/pull/77"'

case_begin "check-release-ready: a worktree behind origin is fast-forwarded; local commits on top are kept; a diverged one refuses"
new_release release/1.2.3
push_to_origin release/1.2.3 late.txt "fix: late"
ready
assert_exit 0
assert_eq "$(git -C "$ORIGIN" rev-parse release/1.2.3)" "$(git rev-parse HEAD)" "fast-forwarded HEAD"
commit_file "$WT" version.txt "1.2.3" "release: 1.2.3"
ready
assert_exit 0
assert_eq "release: 1.2.3" "$(git log -1 --format=%s)" "kept commit"
assert_jq ".release_start_sha == \"$(git -C "$ORIGIN" rev-parse release/1.2.3)\""
push_to_origin release/1.2.3 other.txt "fix: other"
ready
assert_exit 1
assert_stderr_contains "have diverged"

case_begin "check-release-ready: uncommitted changes refuse"
new_release release/1.2.3
echo changed >> README.md
ready
assert_exit 1
assert_stderr_contains "the worktree has uncommitted changes"
assert_stderr_contains '`README.md`'

# ---------------------------------------------------------------- push-release.sh

case_begin "push-release: pushes the version commit to the release branch"
new_release release/1.2.3
START=$(git rev-parse HEAD)
commit_file "$WT" version.txt "1.2.3" "release: 1.2.3"
run_script push-release.sh RELEASE_BRANCH=release/1.2.3 START_SHA="$START" DRY_RUN=false
assert_exit 0
assert_eq "$(git rev-parse HEAD)" "$(git -C "$ORIGIN" rev-parse release/1.2.3)" "origin release tip"
assert_jq ".release_head_sha == \"$(git rev-parse HEAD)\""
git -C "$ORIGIN" rev-parse -q --verify "refs/heads/chore/release-1.2.3" >/dev/null \
  && fail "the worktree's own branch was pushed"

case_begin "push-release: already pushed is a no-op (a resume)"
run_script push-release.sh RELEASE_BRANCH=release/1.2.3 START_SHA="$START" DRY_RUN=false
assert_exit 0
assert_context_contains "nothing to push"

case_begin "push-release: origin moved during the run refuses"
new_release release/1.2.3
START=$(git rev-parse HEAD)
commit_file "$WT" version.txt "1.2.3" "release: 1.2.3"
push_to_origin release/1.2.3 sneak.txt "fix: sneaked in"
MOVED=$(git -C "$ORIGIN" rev-parse release/1.2.3)
run_script push-release.sh RELEASE_BRANCH=release/1.2.3 START_SHA="$START" DRY_RUN=false
assert_exit 1
assert_stderr_contains "FLOW_STOP: release not pushed: origin/release/1.2.3 moved"
assert_eq "$MOVED" "$(git -C "$ORIGIN" rev-parse release/1.2.3)" "origin untouched"

case_begin "push-release: a dry run pushes nothing"
new_release release/1.2.3
START=$(git rev-parse HEAD)
commit_file "$WT" version.txt "1.2.3" "release: 1.2.3"
run_script push-release.sh RELEASE_BRANCH=release/1.2.3 START_SHA="$START" DRY_RUN=true
assert_exit 0
assert_context_contains "[dry run]"
assert_eq "$START" "$(git -C "$ORIGIN" rev-parse release/1.2.3)" "origin untouched"

case_begin "push-release: uncommitted changes from a version hook refuse"
echo dirty >> README.md
run_script push-release.sh RELEASE_BRANCH=release/1.2.3 START_SHA="$START" DRY_RUN=false
assert_exit 1
assert_stderr_contains "a version hook must commit what it changes"
assert_stderr_contains '`README.md`'

# ---------------------------------------------------------------- record-release-tested.sh

# tested — record-release-tested.sh for release/1.2.3, START_SHA=$START.
tested() { run_script record-release-tested.sh RELEASE_BRANCH=release/1.2.3 START_SHA="$START" DRY_RUN=false; }

case_begin "record-release-tested: the worktree on the tip records it"
new_release release/1.2.3
START=$(git rev-parse HEAD)
tested
assert_exit 0
assert_jq ".release_tested_sha == \"$START\""
assert_context_contains "Tests ran on release/1.2.3 at ${START:0:7}"

case_begin "record-release-tested: a version commit on top (a repeated run) records the origin tip"
new_release release/1.2.3
START=$(git rev-parse HEAD)
commit_file "$WT" version.txt "1.2.3" "release: 1.2.3"
tested
assert_exit 0
assert_jq ".release_tested_sha == \"$START\""

case_begin "record-release-tested: a push during the tests refuses"
new_release release/1.2.3
START=$(git rev-parse HEAD)
push_to_origin release/1.2.3 sneak.txt "fix: sneaked in"
MOVED=$(git -C "$ORIGIN" rev-parse release/1.2.3)
tested
assert_exit 1
assert_stderr_contains "FLOW_STOP: release not pushed"
assert_stderr_contains "origin/release/1.2.3 is at ${MOVED:0:7}"

# fixed_and_resumed — a run started at START whose tests failed; a fix merged into the release
# branch and the worktree fast-forwarded to it (FIXED); the resumed tests passed and
# record-release-tested ran (TESTED); then the version commit.
fixed_and_resumed() {
  new_release release/1.2.3
  START=$(git rev-parse HEAD)
  push_to_origin release/1.2.3 fix.txt "fix: the failing test (#13)"
  git fetch -q origin release/1.2.3 || die "fetch failed"
  git merge -q --ff-only origin/release/1.2.3 || die "fast-forward failed"
  FIXED=$(git rev-parse HEAD)
  tested
  TESTED=$(flow_output | jq -r '.release_tested_sha')
  commit_file "$WT" version.txt "1.2.3" "release: 1.2.3"
}

case_begin "push-release: a resume after a fix merged pushes, leased on the post-fix tip"
fixed_and_resumed
assert_eq "$FIXED" "$TESTED" "the recorded tested tip"
run_script push-release.sh RELEASE_BRANCH=release/1.2.3 START_SHA="$START" TESTED_SHA="$TESTED" DRY_RUN=true
assert_exit 0
assert_stderr_contains "--force-with-lease=release/1.2.3:$FIXED"
assert_eq "$FIXED" "$(git -C "$ORIGIN" rev-parse release/1.2.3)" "origin untouched by the dry run"
run_script push-release.sh RELEASE_BRANCH=release/1.2.3 START_SHA="$START" TESTED_SHA="$TESTED" DRY_RUN=false
assert_exit 0
assert_eq "$(git rev-parse HEAD)" "$(git -C "$ORIGIN" rev-parse release/1.2.3)" "origin release tip"

case_begin "push-release: a push after the tests ran still refuses, naming the moved tip"
fixed_and_resumed
push_to_origin release/1.2.3 sneak.txt "fix: sneaked in after the tests"
MOVED=$(git -C "$ORIGIN" rev-parse release/1.2.3)
run_script push-release.sh RELEASE_BRANCH=release/1.2.3 START_SHA="$START" TESTED_SHA="$TESTED" DRY_RUN=false
assert_exit 1
assert_stderr_contains "moved from the tested ${FIXED:0:7} to ${MOVED:0:7}"
assert_stderr_contains "a resume can't test the new tip"
assert_eq "$MOVED" "$(git -C "$ORIGIN" rev-parse release/1.2.3)" "origin untouched"

# ---------------------------------------------------------------- fetch-release-changes.sh

TESTS_CTX='[{"step":"release-test-suite","context":"Build and 512 tests passed."},{"step":"release-check-migration","context":"Migration: no.","structured_output":{"release_gate_note":"Migration: no."}},{"step":"hook-release-test","context":"done"}]'

case_begin "fetch-release-changes: the digest holds the PRs, their issues, the previous notes and the results"
new_release release/1.2.3
cat > "$STUB/merged.json" <<'EOF'
[{"number": 21, "title": "feat(queue): a thing (#12)", "url": "u", "mergedAt": "t",
  "body": "## Summary\n\nThe queue does a thing.\n\n## Test plan\n\nnot this\n\nCloses #12"}]
EOF
echo "The queue issue" > "$STUB/issues/12"
echo '{"tagName": "v1.2.2", "body": "conductor 1.2.2 notes.\n\n## Upgrade notes\n\n- none"}' > "$STUB/release.json"
run_script fetch-release-changes.sh RELEASE_BRANCH=release/1.2.3 DEFAULT_BRANCH=main VERSION=1.2.3 REPO=o/r \
  PRIOR_CONTEXTS="$TESTS_CTX" PATH="$STUB/bin:$PATH" GH_STUB_DIR="$STUB"
assert_exit 0
f=$(flow_output | jq -r '.release_changes_file')
digest=$(cat "$f" 2>/dev/null)
for want in "### #21: feat(queue): a thing (#12)" "The queue does a thing." "Closes #12: The queue issue" \
            "From the GitHub release v1.2.2" '`release-test-suite`: Build and 512 tests passed.' "- Migration: no."; do
  case "$digest" in *"$want"*) ;; *) fail "digest lacks [$want]: $digest" ;; esac
done
case "$digest" in *"not this"*) fail "the digest took more than the Summary" ;; esac
assert_jq '.release_notes_file | endswith("release-notes-1.2.3.md")'

case_begin "fetch-release-changes: without a GitHub release, the last release PR's body"
rm "$STUB/release.json"
echo '[{"number": 3, "title": "release: 1.2.2", "body": "old notes"}]' > "$STUB/prev_prs.json"
run_script fetch-release-changes.sh RELEASE_BRANCH=release/1.2.3 DEFAULT_BRANCH=main VERSION=1.2.3 REPO=o/r \
  PRIOR_CONTEXTS='[]' PATH="$STUB/bin:$PATH" GH_STUB_DIR="$STUB"
assert_exit 0
digest=$(cat "$(flow_output | jq -r '.release_changes_file')")
case "$digest" in *"From the release PR #3 (release: 1.2.2)"*"old notes"*) ;; *) fail "no previous PR body: $digest" ;; esac
case "$digest" in *"No tests ran: this repo has no \`hook-release-test\`."*) ;; *) fail "no no-tests line: $digest" ;; esac

case_begin "fetch-release-changes: a pre-release version keeps its suffix in the header and file names (#4294)"
new_release release/0.24.0-alpha
run_script fetch-release-changes.sh RELEASE_BRANCH=release/0.24.0-alpha DEFAULT_BRANCH=main VERSION=0.24.0-alpha \
  REPO=o/r PRIOR_CONTEXTS='[]' PATH="$STUB/bin:$PATH" GH_STUB_DIR="$STUB"
assert_exit 0
assert_jq '(.release_changes_file | endswith("release-changes-0.24.0-alpha.md")) and (.release_notes_file | endswith("release-notes-0.24.0-alpha.md"))'
assert_eq "# Changes in 0.24.0-alpha" "$(head -1 "$(flow_output | jq -r '.release_changes_file')")" "digest header"

# ---------------------------------------------------------------- open-release-pr.sh

open_pr() { # [ENV=VAL...]
  run_script open-release-pr.sh RELEASE_BRANCH=release/1.2.3 DEFAULT_BRANCH=main VERSION=1.2.3 REPO=o/r \
    MERGE_METHOD=rebase PRIOR_CONTEXTS="$TESTS_CTX" DRY_RUN=false HEAD_POLL_INTERVAL=0 HEAD_POLL_LIMIT=2 \
    PATH="$STUB/bin:$PATH" GH_STUB_DIR="$STUB" "$@"
}

case_begin "open-release-pr: creates the PR with the notes and a release-pr-only block"
new_release release/1.2.3
NOTES=$(scratch_dir)/notes.md
printf 'conductor 1.2.3 does things.\n\n## Included\n\n- #21\n\n\n' > "$NOTES"
HEAD_SHA=$(git rev-parse HEAD)
echo "{\"number\": 90, \"url\": \"https://github.com/o/r/pull/90\", \"headRefOid\": \"$HEAD_SHA\"}" > "$STUB/created_pr.json"
open_pr NOTES_FILE="$NOTES"
assert_exit 0
assert_marker release_pr_created
assert_jq ".release_pr_number == \"90\" and .release_pr_url == \"https://github.com/o/r/pull/90\" and .release_head_sha == \"$HEAD_SHA\""
assert_jq '.pr_number == "90" and .pr_url == "https://github.com/o/r/pull/90"'
case "$(cat "$STUB/created")" in
  *"--title release: 1.2.3"*"base=main head=release/1.2.3"*) ;;
  *) fail "pr create args: $(cat "$STUB/created")" ;;
esac
body=$(cat "$STUB/created.body")
for want in "conductor 1.2.3 does things." "<!-- release-pr-only -->" 'Merge with "Rebase and merge"' \
            '`release-test-suite`: Build and 512 tests passed.' "- Migration: no." "<!-- /release-pr-only -->"; do
  case "$body" in *"$want"*) ;; *) fail "body lacks [$want]: $body" ;; esac
done

case_begin "open-release-pr: an open release PR is reused, never a second one"
rm -f "$STUB/created" "$STUB/calls"
open_pr NOTES_FILE="$NOTES"
assert_exit 0
assert_no_markers
assert_jq '.release_pr_number == "90"'
assert_jq '.pr_number == "90" and .pr_url == "https://github.com/o/r/pull/90"'
[ ! -f "$STUB/created" ] || fail "a second PR was created"
assert_eq 1 "$(grep -c '^pr list' "$STUB/calls")" "reads of a PR whose head is right at once"

case_begin "open-release-pr: a reused PR whose head is stale at first passes once GitHub shows HEAD"
cp "$STUB/release_pr.json" "$STUB/release_pr_next.json"
jq -c '.[0].headRefOid = "0000000000000000000000000000000000000000"' "$STUB/release_pr_next.json" > "$STUB/release_pr.json"
rm -f "$STUB/calls"
open_pr NOTES_FILE="$NOTES"
assert_exit 0
assert_no_markers
assert_jq '.release_pr_number == "90"'
[ ! -f "$STUB/created" ] || fail "a second PR was created"
assert_eq 2 "$(grep -c '^pr list' "$STUB/calls")" "reads"

case_begin "open-release-pr: a reused PR whose head isn't HEAD refuses"
jq -c '.[0].headRefOid = "0000000000000000000000000000000000000000"' "$STUB/release_pr.json" > "$STUB/x" && mv "$STUB/x" "$STUB/release_pr.json"
rm -f "$STUB/calls"
open_pr NOTES_FILE="$NOTES"
assert_exit 1
assert_stderr_contains "not the tested and pushed"
assert_stderr_contains "FLOW_STOP"
assert_stderr_contains "resume from open-release-pr"
assert_stderr_contains "run the release again"
assert_eq 3 "$(grep -c '^pr list' "$STUB/calls")" "reads (the first and HEAD_POLL_LIMIT more)"

case_begin "open-release-pr: a new PR whose head is stale at first passes once GitHub shows HEAD"
rm -f "$STUB/release_pr.json"
jq -c '[.]' "$STUB/created_pr.json" > "$STUB/release_pr_next.json"
jq -c '.headRefOid = "0000000000000000000000000000000000000000"' "$STUB/created_pr.json" > "$STUB/x" && mv "$STUB/x" "$STUB/created_pr.json"
open_pr NOTES_FILE="$NOTES"
assert_exit 0
assert_marker release_pr_created
assert_jq '.release_pr_number == "90"'
[ ! -f "$STUB/release_pr_next.json" ] || fail "the PR wasn't read again"

case_begin "open-release-pr: a dry run opens nothing; no notes fails"
new_release release/1.2.3
open_pr NOTES_FILE="$NOTES" DRY_RUN=true MERGE_METHOD=squash
assert_exit 0
assert_context_contains "[dry run]"
assert_stderr_contains 'Merge with "Squash and merge"'
[ ! -f "$STUB/created" ] || fail "a PR was created in a dry run"
open_pr NOTES_FILE=
assert_exit 1
assert_stderr_contains "no release notes"

case_begin "open-release-pr: a pre-release version keeps its suffix in the title (#4294)"
new_release release/0.24.0-alpha
NOTES_ALPHA=$(scratch_dir)/notes.md
printf 'runkon 0.24.0-alpha does things.\n' > "$NOTES_ALPHA"
HEAD_SHA=$(git rev-parse HEAD)
echo "{\"number\": 91, \"url\": \"https://github.com/o/r/pull/91\", \"headRefOid\": \"$HEAD_SHA\"}" > "$STUB/created_pr.json"
open_pr NOTES_FILE="$NOTES_ALPHA" RELEASE_BRANCH=release/0.24.0-alpha VERSION=0.24.0-alpha
assert_exit 0
assert_marker release_pr_created
case "$(cat "$STUB/created")" in
  *"--title release: 0.24.0-alpha"*"base=main head=release/0.24.0-alpha"*) ;;
  *) fail "pr create args: $(cat "$STUB/created")" ;;
esac

# ---------------------------------------------------------------- release-gate-prompt.sh

H=1111111111111111111111111111111111111111
gate() { # [ENV=VAL...]
  run_script release-gate-prompt.sh VERSION=1.2.3 PR_NUMBER=90 PR_URL=https://github.com/o/r/pull/90 HEAD_SHA=$H \
    DEFAULT_BRANCH=main MERGE_METHOD=rebase DRY_RUN=false "$@"
}

case_begin "release-gate-prompt: the version, PR, head, tests, check-first, breaking changes and notes"
gate CHECK_BEFORE_MERGE="Test the build on a real iPhone." PRIOR_CONTEXTS='[{"step":"release-test-suite","context":"512 tests passed"},{"step":"release-test-smokes","context":"smokes passed: 01ABC"},{"step":"release-check-migration","structured_output":"{\"release_gate_note\":\"Migration: no.\"}"},{"step":"write-release-notes","structured_output":{"breaking_changes":["The foo command is gone."]}}]'
assert_exit 0
assert_jq ".release_approved_head == \"$H\""
p=$(flow_output | jq -r '.release_gate_prompt')
for want in "**Release 1.2.3**, PR #90: https://github.com/o/r/pull/90" 'Head `1111111`' "by rebase" \
            "**Check first:** Test the build on a real iPhone." '`release-test-suite`: 512 tests passed' \
            '`release-test-smokes`: smokes passed: 01ABC' "- The foo command is gone." "- Migration: no." \
            "**Approve** to merge" "**Reject** to leave the PR open"; do
  case "$p" in *"$want"*) ;; *) fail "prompt lacks [$want]: $p" ;; esac
done

case_begin "release-gate-prompt: no test hook, no breaking changes, the default check, a reused PR"
gate PRIOR_CONTEXTS='[{"step":"write-release-notes","structured_output":{"breaking_changes":[]}}]'
p=$(flow_output | jq -r '.release_gate_prompt')
for want in "No tests ran: this repo has no \`hook-release-test\`." "- None found in the notes." \
            "**Check first:** the release notes and the test results"; do
  case "$p" in *"$want"*) ;; *) fail "prompt lacks [$want]: $p" ;; esac
done
case "$p" in *"**Notes:**"*) fail "a Notes section without notes: $p" ;; esac
gate PRIOR_CONTEXTS='[]'
p=$(flow_output | jq -r '.release_gate_prompt')
case "$p" in *"Not checked in this run: the release PR was already open"*) ;; *) fail "reused PR not said: $p" ;; esac

case_begin "release-gate-prompt: a long smokes line keeps its trailing skip reason; over 1500 characters ends in …"
long="Smokes with the branch build:"
for i in 1 2 3 4 5 6 7 8 9 10; do long="$long \`workflow-$i\` pass 01KR00ESZ5ZXM4GY2SABMQ4WK$i,"; done
long="$long \`resolve-base-conflict\` skip (no value for required input head_sha, pr_number, base_branch, conflict_files)."
gate PRIOR_CONTEXTS="$(jq -cn --arg c "$long" '[{"step":"release-test-smokes","context":$c}]')"
assert_exit 0
p=$(flow_output | jq -r '.release_gate_prompt')
case "$p" in *"conflict_files)."*) ;; *) fail "the skip reason was cut: $p" ;; esac
case "$p" in *"…"*) fail "a line under the cap was cut: $p" ;; esac
huge=$(printf 'x%.0s' $(seq 1 1600))
gate PRIOR_CONTEXTS="$(jq -cn --arg c "$huge" '[{"step":"release-test-smokes","context":$c}]')"
p=$(flow_output | jq -r '.release_gate_prompt')
case "$p" in *"$(printf 'x%.0s' $(seq 1 1500))…"*) ;; *) fail "over-cap text not cut at 1500 with …: $p" ;; esac
case "$p" in *"$(printf 'x%.0s' $(seq 1 1501))"*) fail "over-cap text kept past 1500" ;; esac

# checks_ctx CHECK_RESULTS [string|object] — prior_contexts with a wait-for-release-checks entry.
checks_ctx() {
  jq -cn --argjson r "$1" --arg as "${2:-string}" '
    {markers: ["checks_green"], context: "required checks green", check_results: $r}
    | [{step: "wait-for-release-checks", context: .context, structured_output: (if $as == "string" then tojson else . end)}]'
}
# gate_checks CONTEXTS — run the gate and print the prompt between its Check first line and **Tests:**.
gate_checks() {
  gate PRIOR_CONTEXTS="$1"
  flow_output | jq -r '.release_gate_prompt | split("\n\n**Tests:**")[0] | split("\n\n")[2:] | join("\n\n")'
}
UNREAD="**Checks:** Not read in this run; look at the PR."
R_PASS='{"total":8,"passed":8,"skipped":0,"failed":[],"unfinished":[]}'
R_SKIP='{"total":8,"passed":7,"skipped":1,"failed":[],"unfinished":[]}'
R_FAIL='{"total":8,"passed":6,"skipped":0,"failed":[{"name":"Schema Diagram Sync","link":"https://ci/1","bucket":"fail"},{"name":"Preview","link":"https://ci/2","bucket":"cancel"}],"unfinished":[]}'
R_OPEN='{"total":8,"passed":7,"skipped":0,"failed":[],"unfinished":[{"name":"Preview","link":"https://ci/2"}]}'
R_BOTH='{"total":8,"passed":5,"skipped":1,"failed":[{"name":"Sync","link":"https://ci/1","bucket":"fail"}],"unfinished":[{"name":"Preview","link":"https://ci/2"}]}'
R_NONE='{"total":0,"passed":0,"skipped":0,"failed":[],"unfinished":[]}'

case_begin "release-gate-prompt: the checks section, above the tests, for each result (#4105)"
for as in string object; do
  assert_eq "**Checks:** All 8 checks passed." "$(gate_checks "$(checks_ctx "$R_PASS" $as)")" "all passed ($as)"
  assert_eq "**Checks:** All 8 checks passed (1 of them skipped)." "$(gate_checks "$(checks_ctx "$R_SKIP" $as)")" "one skipped ($as)"
  assert_eq '**Failed checks:**
- `Schema Diagram Sync` failed, not required: https://ci/1
- `Preview` was cancelled, not required: https://ci/2

6 of 8 checks passed.' "$(gate_checks "$(checks_ctx "$R_FAIL" $as)")" "failed ($as)"
  assert_eq '**Checks not finished:**
- `Preview` had not finished when the wait ended, not required: https://ci/2

7 of 8 checks passed.' "$(gate_checks "$(checks_ctx "$R_OPEN" $as)")" "unfinished ($as)"
  assert_eq '**Failed checks:**
- `Sync` failed, not required: https://ci/1

**Checks not finished:**
- `Preview` had not finished when the wait ended, not required: https://ci/2

5 of 8 checks passed, 1 skipped.' "$(gate_checks "$(checks_ctx "$R_BOTH" $as)")" "failed and unfinished ($as)"
  assert_eq "**Checks:** None were reported on this head." "$(gate_checks "$(checks_ctx "$R_NONE" $as)")" "none ($as)"
done

case_begin "release-gate-prompt: checks that weren't read are never called passed (#4105)"
# In variables: bash 3.2 brace-expands JSON inside a nested "$(...)".
R_PARTIAL='{"total":8}'
R_MISMATCH='{"total":8,"passed":6,"skipped":0,"failed":[],"unfinished":[]}'
for ctx in '[]' 'not json' \
           '[{"step":"wait-for-release-checks","context":"required checks green on 1111111"}]' \
           '[{"step":"wait-for-release-checks","structured_output":"not json"}]' \
           '[{"step":"wait-for-release-checks","structured_output":"[1]"}]' \
           "$(checks_ctx "$R_PARTIAL")" \
           "$(checks_ctx "$R_MISMATCH")"; do
  assert_eq "$UNREAD" "$(gate_checks "$ctx")" "section for $ctx"
done

case_begin "release-gate-prompt: the last wait-for-release-checks entry wins (#4105)"
a=$(checks_ctx "$R_FAIL"); b=$(checks_ctx "$R_PASS")
no_data='[{"step":"wait-for-release-checks","context":"x"}]'
ctx=$(jq -cn --argjson a "$a" --argjson b "$b" '$a + $b')
assert_eq "**Checks:** All 8 checks passed." "$(gate_checks "$ctx")" "pass after fail"
ctx=$(jq -cn --argjson a "$b" --argjson b "$no_data" '$a + $b')
assert_eq "$UNREAD" "$(gate_checks "$ctx")" "no data after pass"

case_begin "release-gate-prompt: check names are flattened and only plain https links are shown (#4105)"
odd=$(jq -cn '{total: 4, passed: 0, skipped: 0, unfinished: [], failed: [
  {name: "a\u0060b\nc {{version}}", link: "https://ci/1", bucket: "fail"},
  {name: "plain", link: "http://ci/2", bucket: "fail"},
  {name: "spaced", link: "https://ci/3 **x**", bucket: "fail"},
  {name: "none", bucket: "fail"}]}')
assert_eq '**Failed checks:**
- `ab c version}}` failed, not required: https://ci/1
- `plain` failed, not required.
- `spaced` failed, not required.
- `none` failed, not required.

0 of 4 checks passed.' "$(gate_checks "$(checks_ctx "$odd")")" "odd names and links"

case_begin "wait-for-pr-checks.sh's output is what the gate prompt reads (#4105)"
new_release release/1.2.3
jq -nc --arg h "$(git rev-parse HEAD)" '{state: "OPEN", headRefOid: $h, baseRefName: "main", headRefName: "release/1.2.3"}' > "$STUB/pr.json"
echo '[{"name":"Test","bucket":"pass"}]' > "$STUB/checks.json"
wait_then_gate() { # ALL_CHECKS_JSON [ENV=VAL...] — sets SECTION
  echo "$1" > "$STUB/all_checks.json"; shift
  run_script wait-for-pr-checks.sh PATH="$STUB/bin:$PATH" GH_STUB_DIR="$STUB" PR_NUMBER=90 WAIT_ALL_CHECKS=true \
    POLL_INTERVAL=0 WAIT_TIMEOUT=60 "$@"
  assert_exit 0
  ctx=$(flow_output | jq -c '[{step: "wait-for-release-checks", context, structured_output: tojson}]')
  SECTION=$(gate_checks "$ctx")
}
wait_then_gate '[{"name":"Test","bucket":"pass","link":"https://ci/t"},{"name":"Sync","bucket":"pass","link":"https://ci/s"}]'
assert_eq "**Checks:** All 2 checks passed." "$SECTION" "all passed"
wait_then_gate '[{"name":"Test","bucket":"pass","link":"https://ci/t"},{"name":"Sync","bucket":"fail","link":"https://ci/s"}]'
assert_eq '**Failed checks:**
- `Sync` failed, not required: https://ci/s

1 of 2 checks passed.' "$SECTION" "failed"
wait_then_gate '[{"name":"Test","bucket":"pass","link":"https://ci/t"},{"name":"Sync","bucket":"pending","link":"https://ci/s"}]' WAIT_TIMEOUT=0
assert_eq '**Checks not finished:**
- `Sync` had not finished when the wait ended, not required: https://ci/s

1 of 2 checks passed.' "$SECTION" "unfinished"

case_begin "release-gate-prompt: hook-release-ci's note says where the checks ran (#4368)"
gate PRIOR_CONTEXTS='[{"step":"release-ci-checks","structured_output":"{\"release_gate_note\":\"Where the checks ran for 1111111: build: CI (Build: https://ci/b)\"}"},{"step":"hook-release-ci","structured_output":{"release_gate_note":"Where the checks ran for 1111111: build: CI (Build: https://ci/b)"}}]'
assert_eq 1 "$(flow_output | jq -r '.release_gate_prompt' | grep -c -- '^- Where the checks ran for 1111111: build: CI (Build: https://ci/b)$')" "notes at the gate"

case_begin "release-gate-prompt: a missing head fails"
gate HEAD_SHA= PRIOR_CONTEXTS='[]'
assert_exit 1

# ---------------------------------------------------------------- stop-release-checks.sh

case_begin "stop-release-checks: stops with the last wait's reason and the step to resume from (#4368)"
run_script stop-release-checks.sh WORKFLOW_RUN_ID=01RUN PRIOR_CONTEXTS='[{"step":"wait-for-release-checks","context":"old"},{"step":"wait-for-release-checks","context":"required check failing on 1111111:\nTest"},{"step":"hook-release-ci","context":"passed"}]'
assert_exit 1
last=$(printf '%s\n' "$STDERR" | tail -n 1)
case "$last" in
  "FLOW_STOP: not merged: required check failing on 1111111: Test;"*"conductor workflow resume 01RUN --from-step wait-for-release-checks"*) ;;
  *) fail "last line: $last" ;;
esac

case_begin "stop-release-checks: stops without a readable reason too"
for ctx in '' 'not json' '[]'; do
  run_script stop-release-checks.sh WORKFLOW_RUN_ID= PRIOR_CONTEXTS="$ctx"
  assert_exit 1
  assert_stderr_contains "FLOW_STOP: not merged: a required check of the release PR failed or didn't finish;"
done

case_begin "wait-for-pr-checks.sh's report of a failed check is what stop-release-checks reads (#4368)"
echo '[{"name":"Test","bucket":"fail"}]' > "$STUB/checks.json"
run_script wait-for-pr-checks.sh PATH="$STUB/bin:$PATH" GH_STUB_DIR="$STUB" PR_NUMBER=90 WAIT_ALL_CHECKS=true \
  ON_FAIL=report POLL_INTERVAL=0 WAIT_TIMEOUT=60
assert_exit 0
assert_marker checks_failed
run_script stop-release-checks.sh WORKFLOW_RUN_ID=01RUN \
  PRIOR_CONTEXTS="$(flow_output | jq -c '[{step: "wait-for-release-checks", context, structured_output: tojson}]')"
assert_exit 1
assert_stderr_contains "FLOW_STOP: not merged: required check failing on $(git rev-parse --short=7 HEAD): Test;"
echo '[{"name":"Test","bucket":"pass"}]' > "$STUB/checks.json"

# ---------------------------------------------------------------- check-release-head.sh

head_check() { # [ENV=VAL...]
  run_script check-release-head.sh PR_NUMBER=90 REPO=o/r APPROVED_HEAD="$APPROVED" RELEASE_BRANCH=release/1.2.3 \
    DEFAULT_BRANCH=main DRY_RUN=false PATH="$STUB/bin:$PATH" GH_STUB_DIR="$STUB" "$@"
}
pr_json() { # STATE HEAD
  echo "{\"state\": \"$1\", \"headRefOid\": \"$2\", \"baseRefName\": \"main\", \"headRefName\": \"release/1.2.3\", \"mergeCommit\": null}" > "$STUB/pr.json"
}

case_begin "check-release-head: the approved head, open, green: passes"
new_release release/1.2.3
APPROVED=$(git -C "$ORIGIN" rev-parse release/1.2.3)
pr_json OPEN "$APPROVED"
echo '[{"name": "Test", "bucket": "pass"}]' > "$STUB/checks.json"
head_check
assert_exit 0
assert_no_markers

case_begin "check-release-head: a head that moved after the approval refuses"
pr_json OPEN 2222222222222222222222222222222222222222
head_check
assert_exit 1
assert_stderr_contains "FLOW_STOP: release not merged: PR #90's head moved from the approved"

case_begin "check-release-head: the branch moved on origin refuses even when the PR still shows the approved head"
pr_json OPEN "$APPROVED"
push_to_origin release/1.2.3 late.txt "fix: late"
head_check
assert_exit 1
assert_stderr_contains "release/1.2.3 moved from the approved"

case_begin "check-release-head: a closed PR, a wrong base and a failing check refuse"
new_release release/1.2.3
APPROVED=$(git -C "$ORIGIN" rev-parse release/1.2.3)
pr_json CLOSED "$APPROVED"
head_check
assert_exit 1
assert_stderr_contains "PR #90 is CLOSED, not open"
pr_json OPEN "$APPROVED"
jq -c '.baseRefName = "develop"' "$STUB/pr.json" > "$STUB/x" && mv "$STUB/x" "$STUB/pr.json"
head_check
assert_exit 1
assert_stderr_contains "targets 'develop', not main"
pr_json OPEN "$APPROVED"
echo '[{"name": "Test", "bucket": "fail"}]' > "$STUB/checks.json"
head_check
assert_exit 1
assert_stderr_contains "required check failing"
echo '[{"name": "Test", "bucket": "pending"}]' > "$STUB/checks.json"
head_check
assert_exit 1
assert_stderr_contains "required checks still running"

case_begin "check-release-head: already merged at the approved head passes (a resume)"
pr_json MERGED "$APPROVED"
head_check
assert_exit 0
assert_marker release_already_merged

# ---------------------------------------------------------------- merge-release.sh

merge() { # [ENV=VAL...]
  run_script merge-release.sh PR_NUMBER=90 REPO=o/r APPROVED_HEAD="$APPROVED" MERGE_METHOD=rebase DRY_RUN=false \
    PATH="$STUB/bin:$PATH" GH_STUB_DIR="$STUB" "$@"
}

case_begin "merge-release: merges by the configured method at the approved head, keeping the branch"
new_release release/1.2.3
APPROVED=$(git -C "$ORIGIN" rev-parse release/1.2.3)
pr_json OPEN "$APPROVED"
merge
assert_exit 0
assert_marker merged
assert_eq "pr merge 90 --rebase --match-head-commit $APPROVED" "$(cat "$STUB/merge")" "merge args"
rm "$STUB/merge"
merge MERGE_METHOD=squash
assert_eq "pr merge 90 --squash --match-head-commit $APPROVED" "$(cat "$STUB/merge")" "squash args"

case_begin "merge-release: already merged does nothing; a moved head and a bad method refuse; a dry run merges nothing"
rm "$STUB/merge"
pr_json MERGED "$APPROVED"
merge
assert_exit 0
[ ! -f "$STUB/merge" ] || fail "merged twice"
pr_json OPEN 2222222222222222222222222222222222222222
merge
assert_exit 1
assert_stderr_contains "FLOW_STOP: release not merged"
[ ! -f "$STUB/merge" ] || fail "merged a moved head"
merge MERGE_METHOD=fast-forward
assert_exit 1
assert_stderr_contains "MERGE_METHOD must be rebase, squash or merge"
pr_json OPEN "$APPROVED"
merge DRY_RUN=true
assert_exit 0
[ ! -f "$STUB/merge" ] || fail "merged in a dry run"

# ---------------------------------------------------------------- confirm-release-merged.sh

confirm() { # [ENV=VAL...]
  run_script confirm-release-merged.sh PR_NUMBER=90 REPO=o/r APPROVED_HEAD="$APPROVED" DEFAULT_BRANCH=main DRY_RUN=false \
    MERGE_POLL_INTERVAL=0 MERGE_POLL_LIMIT=1 PATH="$STUB/bin:$PATH" GH_STUB_DIR="$STUB" "$@"
}

case_begin "confirm-release-merged: merged at the approved head exports the merge commit"
echo "{\"state\": \"MERGED\", \"headRefOid\": \"$APPROVED\", \"mergeCommit\": {\"oid\": \"abcdef1234567890abcdef1234567890abcdef12\"}}" > "$STUB/pr.json"
confirm
assert_exit 0
assert_jq '.release_merge_commit == "abcdef1234567890abcdef1234567890abcdef12"'

case_begin "confirm-release-merged: a merged PR whose head is stale at first passes once GitHub shows the approved head"
mv "$STUB/pr.json" "$STUB/pr_next.json"
jq -c '.headRefOid = "2222222222222222222222222222222222222222"' "$STUB/pr_next.json" > "$STUB/pr.json"
confirm
assert_exit 0
assert_jq '.release_merge_commit == "abcdef1234567890abcdef1234567890abcdef12"'

case_begin "confirm-release-merged: merged at another head fails loudly; still open fails"
echo '{"state": "MERGED", "headRefOid": "2222222222222222222222222222222222222222", "mergeCommit": {"oid": "abc"}}' > "$STUB/pr.json"
confirm
assert_exit 1
assert_stderr_contains "can't be undone"
case "$STDERR" in *FLOW_STOP*) fail "a wrong merge must fail, not stop" ;; esac
pr_json OPEN "$APPROVED"
confirm
assert_exit 1
assert_stderr_contains "is still open: nothing was merged"

# ---------------------------------------------------------------- record-release-rejection.sh

reject() { # [ENV=VAL...]
  run_script record-release-rejection.sh PR_NUMBER=90 REPO=o/r HEAD_SHA="$APPROVED" WORKFLOW_RUN_ID=01RUN DRY_RUN=false \
    PATH="$STUB/bin:$PATH" GH_STUB_DIR="$STUB" "$@"
}

case_begin "record-release-rejection: posts the note, leaves the PR open and stops with it"
new_release release/1.2.3
APPROVED=$(git -C "$ORIGIN" rev-parse release/1.2.3)
reject NOTE="The notes miss #3900."
assert_exit 1
assert_stderr_contains "FLOW_STOP: release rejected at the gate: The notes miss #3900.; the PR stays open"
case "$(cat "$STUB/comment" 2>/dev/null)" in
  *"conductor-release-gate run=01RUN"*"The notes miss #3900."*) ;;
  *) fail "comment: $(cat "$STUB/comment" 2>/dev/null)" ;;
esac
grep -E "pr (merge|close)" "$STUB/calls" >/dev/null && fail "the PR was merged or closed: $(cat "$STUB/calls")"

case_begin "record-release-rejection: a resume doesn't post twice; a dry run posts nothing"
jq -Rs '[{body: .}]' "$STUB/comment" > "$STUB/comments.json"
rm "$STUB/comment"
reject NOTE="The notes miss #3900."
assert_exit 1
[ ! -f "$STUB/comment" ] || fail "posted twice"
reject NOTE="Another note." DRY_RUN=true
assert_exit 1
[ ! -f "$STUB/comment" ] || fail "posted in a dry run"
assert_stderr_contains "FLOW_STOP: release rejected at the gate: Another note."

# ---------------------------------------------------------------- release-done.sh

case_begin "release-done: after_merge lines, then the hooks' manual steps, then the worktree"
run_script release-done.sh VERSION=1.2.3 PR_NUMBER=90 PR_URL=u MERGE_COMMIT=abcdef1234 DEFAULT_BRANCH=main \
  MILESTONE=1.2.3 AFTER_MERGE="Tag v1.2.3.
Close the milestone." DRY_RUN=false \
  PRIOR_CONTEXTS='[{"step":"release-after-merge","structured_output":{"release_manual_step":"Run finish.sh 1.2.3."}}]'
assert_exit 0
assert_stdout_contains "Release 1.2.3 is merged into main: PR #90 (u), merge commit abcdef1."
assert_stdout_contains "1. Tag v1.2.3."
assert_stdout_contains "2. Close the milestone."
assert_stdout_contains "3. Run finish.sh 1.2.3."
assert_stdout_contains "4. Remove this run's worktree"
assert_context_contains "3. Run finish.sh 1.2.3."

case_begin "release-done: with nothing configured, close the milestone"
run_script release-done.sh VERSION=1.2.3 PR_NUMBER=90 MILESTONE=1.2.3 AFTER_MERGE= PRIOR_CONTEXTS='[]' DRY_RUN=false
assert_exit 0
assert_stdout_contains "1. Close the milestone 1.2.3 if it is still open."
assert_stdout_contains "2. Remove this run's worktree"

# Each case with a REPO_SLUG passes the stub PATH, so it never reaches the real conductor.
case_begin "release-done: syncs the tickets after the release"
STUB=$(scratch_dir); write_stub "$STUB"
run_script release-done.sh PATH="$STUB/bin:$PATH" GH_STUB_DIR="$STUB" REPO_SLUG=myrepo \
  VERSION=1.2.3 PR_NUMBER=90 DEFAULT_BRANCH=main MILESTONE=1.2.3 AFTER_MERGE= PRIOR_CONTEXTS='[]' DRY_RUN=false
assert_exit 0
assert_eq "tickets sync myrepo" "$(cat "$STUB/conductor_calls" 2>/dev/null)" "conductor calls"
assert_stdout_contains "Release 1.2.3 is merged into main: PR #90."
assert_stdout_contains "1. Close the milestone 1.2.3 if it is still open."
assert_stdout_not_contains "tickets sync"
require_flow_output

case_begin "release-done: a failing sync only warns"
STUB=$(scratch_dir); write_stub "$STUB"
touch "$STUB/tickets_sync_fail"
run_script release-done.sh PATH="$STUB/bin:$PATH" GH_STUB_DIR="$STUB" REPO_SLUG=myrepo \
  VERSION=1.2.3 PR_NUMBER=90 DEFAULT_BRANCH=main MILESTONE=1.2.3 AFTER_MERGE= PRIOR_CONTEXTS='[]' DRY_RUN=false
assert_exit 0
assert_eq "tickets sync myrepo" "$(cat "$STUB/conductor_calls" 2>/dev/null)" "conductor calls"
assert_stderr_contains "warning: conductor tickets sync myrepo failed"
assert_stdout_contains "1. Close the milestone 1.2.3 if it is still open."
assert_context_contains "Release 1.2.3 is merged into main"

case_begin "release-done: a dry run syncs nothing"
STUB=$(scratch_dir); write_stub "$STUB"
run_script release-done.sh PATH="$STUB/bin:$PATH" GH_STUB_DIR="$STUB" REPO_SLUG=myrepo \
  VERSION=1.2.3 MILESTONE=1.2.3 AFTER_MERGE= PRIOR_CONTEXTS='[]' DRY_RUN=true
assert_exit 0
[ ! -f "$STUB/conductor_calls" ] || fail "a dry run ran: $(cat "$STUB/conductor_calls")"
assert_stderr_contains "[dry run] would run: conductor tickets sync myrepo"

case_begin "release-done: without a repo slug, no sync"
STUB=$(scratch_dir); write_stub "$STUB"
run_script release-done.sh PATH="$STUB/bin:$PATH" GH_STUB_DIR="$STUB" \
  VERSION=1.2.3 PR_NUMBER=90 MILESTONE=1.2.3 AFTER_MERGE= PRIOR_CONTEXTS='[]' DRY_RUN=false
assert_exit 0
[ ! -f "$STUB/conductor_calls" ] || fail "synced without a slug: $(cat "$STUB/conductor_calls")"

case_begin "release.wf: release-done gets the repo's slug"
awk '/script release-done/ { on = 1 } on { print } on && /^    }/ { exit }' "$WORKFLOWS/release.wf" \
  | grep 'REPO_SLUG = "{{repo_name}}"' >/dev/null || fail "release-done must get REPO_SLUG to sync the tickets (#4574)"

# ---------------------------------------------------------------- the workflow's order

case_begin "release.wf: the gate guards the merge; the head check runs in the parent before release-merge"
wf="$WORKFLOWS/release.wf"
order=$(grep -E '^[[:space:]]*(script|call|gate|unless|if) ' "$wf" | sed -E 's/^[[:space:]]+//; s/[[:space:]]*\{.*$//')
pos() { printf '%s\n' "$order" | awk -v w="$1" '$0 == w { print NR; exit }'; }
for pair in "script check-release-ready:call workflow hook-release-test" \
            "call workflow hook-release-test:script record-release-tested" \
            "script record-release-tested:call workflow hook-release-version" \
            "call workflow hook-release-test:call workflow hook-release-version" \
            "call workflow hook-release-version:script push-release" \
            "script push-release:script open-release-pr" \
            "script wait-for-release-checks:call workflow hook-release-ci" \
            "call workflow hook-release-ci:if wait-for-release-checks.checks_failed" \
            "if wait-for-release-checks.checks_failed:script stop-release-checks" \
            "script stop-release-checks:script release-gate-prompt" \
            "script release-gate-prompt:gate human_review" \
            "unless human_review.rejected:script check-release-head" \
            "script check-release-head:call workflow release-merge" \
            "call workflow release-merge:script confirm-release-merged" \
            "call workflow hook-release-after-merge:script delete-release-branch" \
            "script delete-release-branch:script release-done"; do
  a=$(pos "${pair%%:*}"); b=$(pos "${pair#*:}")
  if [ -z "$a" ] || [ -z "$b" ] || [ "$a" -ge "$b" ]; then
    fail "expected [${pair%%:*}] before [${pair#*:}] in release.wf"
  fi
done
awk '/script wait-for-release-checks/ { on = 1 } on { print } on && /^  }/ { exit }' "$wf" \
  | grep 'WAIT_ALL_CHECKS = "true"' >/dev/null || fail "wait-for-release-checks must wait for every check (#4105)"
awk '/script wait-for-release-checks/ { on = 1 } on { print } on && /^  }/ { exit }' "$wf" \
  | grep 'ON_FAIL = "report"' >/dev/null || fail "wait-for-release-checks must leave a failure to hook-release-ci (#4368)"
grep -E '^ +local_suite boolean$' "$wf" >/dev/null || fail "release has no local_suite input"
for hook in hook-release-test hook-release-ci; do
  block=$(awk -v h="call workflow $hook " 'index($0, h) { on = 1 } on { print } on && /^  }/ { exit }' "$wf")
  case "$block" in *"optional = true"*) ;; *) fail "$hook isn't optional" ;; esac
  case "$block" in *'local_suite    = "{{local_suite}}"'*) ;; *) fail "$hook doesn't get local_suite" ;; esac
done
case "$block" in *'head_sha       = "{{release_head_sha}}"'*) ;; *) fail "hook-release-ci doesn't get the release commit" ;; esac
awk '/script push-release/ { on = 1 } on { print } on && /^  }/ { exit }' "$wf" \
  | grep 'TESTED_SHA = "{{release_tested_sha}}"' >/dev/null || fail "push-release must lease on the tip the tests ran on (#4258)"
block=$(awk '/script delete-release-branch/ { on = 1 } on { print } on && /^    }/ { exit }' "$wf")
case "$block" in *'APPROVED_HEAD = "{{release_approved_head}}"'*) ;; *) fail "delete-release-branch must lease on the approved head (#4783)" ;; esac
case "$block" in *'DELETES_BRANCH = "{{release_deletes_branch}}"'*) ;; *) fail "delete-release-branch doesn't get [release] deletes_branch (#4783)" ;; esac
grep -E 'on_reject *= *continue' "$wf" >/dev/null || fail "the gate must continue on reject, to post the note"
grep -E 'call workflow release-merge' "$WORKFLOWS/release.wf" >/dev/null || fail "release-merge isn't a child workflow"
grep -E '^[[:space:]]*optional' "$WORKFLOWS/release-merge.wf" >/dev/null && fail "release-merge must not be optional"

# ---------------------------------------------------------------- downstream fixtures

case_begin "ios-app-milestone: the iPhone check and the hand steps come from its settings"
new_release release/1.4.1 "$FIXTURES/ios-app-milestone/pipeline.toml"
echo '[{"title": "1.4.1"}]' > "$STUB/milestones.json"
ready BASE_BRANCH=release/1.4.1
assert_exit 0
assert_jq '.release_milestone == "1.4.1" and .release_merge_method == "rebase"'
check_first=$(flow_output | jq -r '.release_check_before_merge')
after=$(flow_output | jq -r '.release_after_merge')
assert_eq "Test the 1.4.1 build on a real iPhone against a running conductor server." "$check_first" "check first"
gate VERSION=1.4.1 CHECK_BEFORE_MERGE="$check_first" PRIOR_CONTEXTS='[]'
assert_jq '.release_gate_prompt | contains("**Check first:** Test the 1.4.1 build on a real iPhone")'
run_script release-done.sh VERSION=1.4.1 PR_NUMBER=5 MILESTONE=1.4.1 AFTER_MERGE="$after" PRIOR_CONTEXTS='[]' DRY_RUN=false
assert_stdout_contains "1. Tag v1.4.1 on main and push the tag."
assert_stdout_contains "2. Create the GitHub release v1.4.1 from the release PR's notes."
assert_stdout_contains "3. Close the 1.4.1 milestone."

case_begin "ios-app-milestone: the version hook sets only MARKETING_VERSION, once"
mkdir -p Conductor.xcodeproj
cp "$FIXTURES/ios-app-milestone/project.pbxproj" Conductor.xcodeproj/
git add -A && git commit -q -m "chore: project"
before=$(git rev-list --count HEAD)
STDOUT=$(VERSION=1.4.1 bash "$FIXTURES/ios-app-milestone/release-version.sh" 2>&1); EXIT=$?
assert_exit 0
assert_eq "release: 1.4.1" "$(git log -1 --format=%s)" "version commit"
assert_eq "2" "$(grep -c 'MARKETING_VERSION = 1.4.1;' Conductor.xcodeproj/project.pbxproj)" "MARKETING_VERSION"
assert_eq "2" "$(grep -c 'CURRENT_PROJECT_VERSION = 1;' Conductor.xcodeproj/project.pbxproj)" "build number"
assert_eq "Conductor.xcodeproj/project.pbxproj" "$(git diff-tree --no-commit-id --name-only -r HEAD)" "files in the commit"
STDOUT=$(VERSION=1.4.1 bash "$FIXTURES/ios-app-milestone/release-version.sh" 2>&1); EXIT=$?
assert_exit 0
assert_eq "$((before + 1))" "$(git rev-list --count HEAD)" "commits after a second run"
assert_context_contains "already 1.4.1"

case_begin "ios-app-fix-version: an X.Y branch and no GitHub milestone"
new_release release/2.7 "$FIXTURES/ios-app-fix-version/pipeline.toml"
echo '[]' > "$STUB/milestones.json"
ready BASE_BRANCH=release/2.7
assert_exit 0
assert_jq '.release_version == "2.7" and .release_milestone == ""'
assert_jq '.release_check_before_merge == "The 2.7 build has been submitted to the App Store."'
assert_jq '.release_after_merge | contains("GitHub Release Actions workflow for 2.7")'
grep -e milestone "$STUB/calls" >/dev/null && fail "the milestone was looked up"

case_begin "ios-app-fix-version: its own release-merge runs merge-release.py; the parent's head check refuses a moved head before it, and confirm-release-merged catches a merge that didn't happen"
grep -E '^workflow release-merge \{' "$FIXTURES/ios-app-fix-version/release-merge.wf" >/dev/null || fail "the fixture doesn't replace release-merge"
mkdir -p scripts
cp "$FIXTURES/ios-app-fix-version/merge-release.py" scripts/
APPROVED=$(git -C "$ORIGIN" rev-parse release/2.7)
echo "{\"state\": \"OPEN\", \"headRefOid\": \"2222222222222222222222222222222222222222\", \"baseRefName\": \"main\", \"headRefName\": \"release/2.7\", \"mergeCommit\": null}" > "$STUB/pr.json"
run_script check-release-head.sh PR_NUMBER=90 REPO=o/r APPROVED_HEAD="$APPROVED" RELEASE_BRANCH=release/2.7 \
  DEFAULT_BRANCH=main DRY_RUN=false PATH="$STUB/bin:$PATH" GH_STUB_DIR="$STUB"
assert_exit 1
assert_stderr_contains "head moved from the approved"
log=$(scratch_dir)/merge.log
jq -c --arg h "$APPROVED" '.headRefOid = $h' "$STUB/pr.json" > "$STUB/x" && mv "$STUB/x" "$STUB/pr.json"
STDOUT=$(PATH="$STUB/bin:$PATH" GH_STUB_DIR="$STUB" MERGE_RELEASE_LOG="$log" PR_NUMBER=90 REPO=o/r APPROVED_HEAD="$APPROVED" \
  bash "$FIXTURES/ios-app-fix-version/ios-app-merge-release.sh" 2>&1); EXIT=$?
assert_exit 0
assert_marker merged
assert_eq "merge-release.py --check
merge-release.py " "$(cat "$log")" "merge-release.py calls"
run_script confirm-release-merged.sh PR_NUMBER=90 REPO=o/r APPROVED_HEAD="$APPROVED" DEFAULT_BRANCH=main DRY_RUN=false \
  MERGE_POLL_INTERVAL=0 MERGE_POLL_LIMIT=0 PATH="$STUB/bin:$PATH" GH_STUB_DIR="$STUB"
assert_exit 1
assert_stderr_contains "is still open: nothing was merged"

cd / || true
finish
