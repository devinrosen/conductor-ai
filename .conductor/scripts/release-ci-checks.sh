#!/usr/bin/env bash
# release-ci-checks.sh — conductor-ai's hook-release-ci (#4368), after the wait for the release PR's
# CI and before the gate. The full suite runs in that CI, on the release commit, so this script
# reads what CI ran there and runs on this machine only the rest. Not in the pipeline base.
#
# 1. The PR's checks are read now, not taken from the wait step, so a resume sees CI as it is. A
#    failed or cancelled check, required or not, stops the run with its link and the steps that drop
#    the release commit. So does a required check that hasn't finished. Only the checks of the PR's
#    head count, and a cancelled check that a newer run of the same commit replaced counts as that
#    newer run (lib-pr-checks.sh, #4775).
# 2. CI's report (ci-check-result.sh --report) says what really ran: a job whose steps were skipped
#    is green too. An unreadable report is no evidence, and everything runs here.
# 3. Each check with a passed `ran:` step counts; the others run here:
#      build             ran: cargo build --workspace
#      workspace tests   the list of passed tests; only the tests it lacks run here, such as the
#                        ones only macOS compiles
#      clippy            ran: cargo clippy -p <crate>, for every crate
#      format            ran: cargo fmt
#      Pipeline Scripts  ran: pipeline script tests
#      Pipeline Base     ran: pipeline base tests
#    On macOS, Pipeline Scripts runs here even when CI ran it (#4773): CI runs on Linux only, and
#    ticket-to-pr's first verify may run only the script tests near the change, so this is the one
#    full run with macOS's bash 3.2 and BSD tools. On Linux it is as the others.
#    The first failure here stops the run like one in CI. Log: release-ci-checks.log in the
#    worktree's git directory.
# 4. Where each check ran goes into the release PR's description, in a section of its own inside the
#    `<!-- release-pr-only -->` block (so it stays out of the release notes), and to the gate.
#
# With LOCAL_SUITE=true the full suite already ran before the push (release-test-suite.sh), so
# nothing runs here: 1 still stops, and what CI lacks is reported as run before the push.
#
# Env: VERSION, RELEASE_BRANCH, DEFAULT_BRANCH, REPO (owner/name), PR_NUMBER, HEAD_SHA (the release
#      commit), LOCAL_SUITE, DRY_RUN ("true" calls nothing).
# Emits: release_gate_note, the same text as the context.
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)" || exit 1
# shellcheck source=lib-pr-checks.sh
source "$(lib_path lib-pr-checks.sh)" || exit 1
# shellcheck source=lib-release-config.sh
source "$(lib_path lib-release-config.sh)" || exit 1
# shellcheck source=lib-check-text.sh
source "$(lib_path lib-check-text.sh)" || exit 1
# shellcheck source=lib-dirty-tree.sh
source "$(lib_path lib-dirty-tree.sh)" || exit 1

CRATES="conductor-base conductor-verify conductor-core conductor-cli conductor-tui conductor-server"
SECTION_START="<!-- release-ci-checks -->"
SECTION_END="<!-- /release-ci-checks -->"

# A deliberate stop: one FLOW_STOP line, the last on stderr. An error: the run fails.
stop() { printf 'FLOW_STOP: release not merged: %s\n' "$(release_flat "$*")" >&2; exit 1; }
fail() { printf 'release: %s\n' "$(release_flat "$*")" >&2; exit 1; }

emit() { # TEXT
  jq -n --arg c "$1" '{markers: [], context: $c, release_gate_note: $c}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

if [ "${DRY_RUN:-}" = "true" ]; then
  emit "[dry run] CI's result for the release commit was not read, and no check ran."
  exit 0
fi

VERSION=${VERSION:-}
RELEASE=${RELEASE_BRANCH:-}
DEFAULT_BRANCH=${DEFAULT_BRANCH:-}
REPO=${REPO:-}
PR_NUMBER=${PR_NUMBER:-}
SHA=${HEAD_SHA:-}
LOCAL_SUITE=${LOCAL_SUITE:-}
[ -n "${VERSION}" ] || fail "no version"
RELEASE="${RELEASE:-release/${VERSION}}"
[ -n "${DEFAULT_BRANCH}" ] || fail "no default branch"
[[ "${REPO}" =~ ^[^/[:space:]]+/[^/[:space:]]+$ ]] || fail "no valid repository (got '${REPO}')"
[[ "${PR_NUMBER}" =~ ^[0-9]+$ ]] || fail "no valid release PR number (got '${PR_NUMBER}')"
[[ "${SHA}" =~ ^[0-9a-f]{40}$ ]] || fail "no valid release commit (got '${SHA}')"
SHORT="${SHA:0:7}"

ROOT=$(git rev-parse --show-toplevel) || fail "not in a git worktree"
cd "${ROOT}" || exit 1
HEAD=$(git rev-parse HEAD) || fail "could not read HEAD"
[ "${HEAD}" = "${SHA}" ] \
  || stop "the worktree is at ${HEAD:0:7}, not at the release PR's head ${SHORT}, so its checks would test something else; resume with \`conductor workflow resume <run_id> --from-step workflow:hook-release-test\`"
[ -z "$(git status --porcelain --untracked-files=no)" ] \
  || stop "the release worktree has uncommitted changes: $(dirty_files --untracked-files=no); discard them and resume"

WORK=$(mktemp -d "${TMPDIR:-/tmp}/release-ci-checks.XXXXXX") || fail "could not create a temp dir"
trap 'rm -rf "${WORK}"' EXIT
LOG="$(git rev-parse --absolute-git-dir)/release-ci-checks.log" || fail "not in a git worktree"
: > "${LOG}" || fail "could not write ${LOG}"

FIX="To fix it: (1) merge the fix into ${RELEASE}; (2) in ${ROOT}, take it and make the release commit last again: \`git fetch origin && git merge --ff-only origin/${RELEASE}\`, \`git rebase --onto ${SHA}~1 ${SHA}\`, \`scripts/release/bump.sh ${VERSION}\`, \`git push --force-with-lease origin HEAD:${RELEASE}\`; (3) \`conductor workflow resume <run_id> --from-step workflow:hook-release-test\`."
RERUN="\`conductor workflow resume <run_id> --from-step wait-for-release-checks\`"

# ---------------------------------------------------------------- the PR's checks

# read_pr — the PR's head and body, in PR_JSON; stops when the head isn't the release commit.
read_pr() {
  local head
  PR_JSON=$(gh_retry gh pr view "${PR_NUMBER}" --repo "${REPO}" --json headRefOid,body) \
    || fail "could not read PR #${PR_NUMBER}"
  head=$(jq -r '.headRefOid // ""' <<< "${PR_JSON}")
  [ "${head}" = "${SHA}" ] \
    || stop "PR #${PR_NUMBER}'s head is ${head:0:7}, not the release commit ${SHORT}: someone pushed to ${RELEASE}; run the release again"
}

read_pr
read_all_checks "${PR_NUMBER}" "${REPO}" || fail "${ALL_CHECKS_ERROR}"
read_required_checks "${PR_NUMBER}" "${REPO}" || fail "${CHECKS_ERROR}"
add_unregistered_required "${DEFAULT_BRANCH}" "${REPO}"

# LISTED: jq that prints checks as "`name` failed (link), …".
LISTED='map("`\(.name // "" | tostring | gsub("[`\\r\\n\\t]"; " "))`"
    + (if .bucket == "fail" then " failed" elif .bucket == "cancel" then " was cancelled" else "" end)
    + (if ((.link // "") | startswith("https://")) then " (\(.link))" else "" end)) | join(", ")'
FAILED=$(jq -r --argjson required "${CHECKS}" '
  . as $all | $all + [$required[] | select(.name as $n | all($all[]; .name != $n))]
  | map(select(.bucket == "fail" or .bucket == "cancel")) | '"${LISTED}" <<< "${ALL_CHECKS}") \
  || fail "could not read the checks of PR #${PR_NUMBER}"
[ -z "${FAILED}" ] \
  || stop "CI failed on the release commit ${SHORT}: ${FAILED}. ${FIX} If the job was only flaky, rerun it instead, then ${RERUN}."
UNFINISHED=$(jq -r 'map(select(.bucket | IN("pass", "skipping", "fail", "cancel") | not)) | '"${LISTED}" <<< "${CHECKS}") \
  || fail "could not read the required checks of PR #${PR_NUMBER}"
[ -z "${UNFINISHED}" ] \
  || stop "required checks haven't finished on the release commit ${SHORT}: ${UNFINISHED}. When they have, ${RERUN}."

# ---------------------------------------------------------------- what CI ran

REPORT="${WORK}/report/report.json"
NO_REPORT=""
mkdir "${WORK}/report" || fail "could not create a temp dir"
CI_SCRIPT=$(lib_path ci-check-result) || exit 1
if ! GH_REPO="${REPO}" lib_run "${CI_SCRIPT}" --report "${SHA}" --dir "${WORK}/report" \
  || ! jq -e '(.checks | type) == "object" and (.tests | type) == "object"' "${REPORT}" > /dev/null 2>&1; then
  NO_REPORT="CI's report could not be read"
  echo "release-ci-checks: ${NO_REPORT}, so nothing counts as run by CI" >&2
  echo '{"checks": {}, "tests": {"result": "missing"}}' > "${REPORT}"
fi
FAILED=$(jq -r '[.checks | to_entries[] | select(.value.result == "fail")
  | {name: .key, bucket: "fail", link: .value.url}] | '"${LISTED}" "${REPORT}") || fail "could not read CI's report"
[ -z "${FAILED}" ] \
  || stop "CI failed on the release commit ${SHORT}: ${FAILED}. ${FIX} If the job was only flaky, rerun it instead, then ${RERUN}."

# job_link FILTER — "CI (<job>: <link>)" for the report entry FILTER selects.
job_link() {
  jq -r --arg name "${2:-}" "$1"' | "CI" + (if ((.url // "") | startswith("https://"))
    then " (\(.job // "" | gsub("[\\r\\n\\t`]"; " ")): \(.url))" else "" end)' "${REPORT}"
}

# ci_ran NAME… — succeeds when CI has a passed `ran:` step for every NAME, with CI_AT the job link;
# else WHY says what is missing.
ci_ran() {
  local name result
  CI_AT=""
  WHY=""
  for name in "$@"; do
    result=$(jq -r --arg n "${name}" '.checks[$n].result // ""' "${REPORT}")
    case "${result}" in
      pass) ;;
      not_run) WHY="CI skipped its \`ran: ${name}\` step" ;;
      pending) WHY="CI hasn't finished \`ran: ${name}\`" ;;
      *) WHY="${NO_REPORT:-CI has no \`ran: ${name}\` step on this commit}" ;;
    esac
    [ -z "${WHY}" ] || return 1
  done
  CI_AT=$(job_link '.checks[$name]' "$1")
}

# ---------------------------------------------------------------- the rest, on this machine

# The commands get none of this step's variables: the fixture tests would read them as their own.
CLEAN_ENV=(env -u VERSION -u RELEASE_BRANCH -u DEFAULT_BRANCH -u REPO -u PR_NUMBER -u HEAD_SHA
  -u LOCAL_SUITE -u DRY_RUN -u GH_REPO -u PIPELINE_BASE_FULL)

run_here() { # LABEL COMMAND…
  local label="$1"
  shift
  echo "== ${label}: $*" >> "${LOG}"
  echo "release-ci-checks: ${label} runs here: $(cut -c 1-300 <<< "$*")" >&2
  if ! "${CLEAN_ENV[@]}" "$@" >> "${LOG}" 2>&1 < /dev/null; then
    echo "release-ci-checks: ${label} failed; the last lines of ${LOG}:" >&2
    tail -n 30 "${LOG}" >&2
    stop "${label} failed on this machine on the release commit ${SHORT} (\`$(cut -c 1-300 <<< "$*")\`, log: ${LOG}). ${FIX} If it was only flaky, a plain \`conductor workflow resume <run_id>\` runs it again."
  fi
}

LINES=()
add_line() { LINES+=("$1"); }

# With LOCAL_SUITE, the commit the suite ran on: the one before the version commit.
TESTED="${SHORT}"
if [ "$(git log -1 --format=%s)" = "release: ${VERSION}" ]; then
  TESTED=$(git rev-parse --short=7 HEAD~1) || fail "the release commit has no parent"
fi
BEFORE_PUSH="this machine, before the push, on ${TESTED} (local_suite)"

# check LABEL NAMES COMMAND… — CI's pass, or COMMAND here. NAMES are the `ran:` names it needs, one
# per line.
check() {
  local label="$1" name
  local -a names=()
  while IFS= read -r name; do names+=("${name}"); done <<< "$2"
  shift 2
  if ci_ran "${names[@]}"; then
    add_line "${label}: ${CI_AT}"
  elif [ "${LOCAL_SUITE}" = "true" ]; then
    add_line "${label}: ${BEFORE_PUSH}; ${WHY}"
  else
    run_here "${label}" "$@"
    add_line "${label}: this machine; ${WHY}"
  fi
}

# REST_FILTER — from `cargo nextest list`'s JSON and CI's two lists: how many tests this machine
# selects, how many of them CI didn't pass, and the nextest filter for those. The same rules as
# conductor-verify's pipeline::verify_run::test_list: a binary with a test name that would need
# quoting runs whole, and a filter over 100,000 characters means every test.
REST_FILTER='
  def set: split("\n") | map(select(. != "") | {key: ., value: true}) | from_entries;
  ($failed | set) as $f | ($passed | set) as $p
  | [."rust-suites" | to_entries[] | .key as $b | (.value.testcases // {}) | to_entries[]
      | select((.value.ignored | not) and .value."filter-match".status == "matches")
      | {b: $b, n: .key}] as $all
  | if ($all | length) == 0 then error("no tests") else . end
  | [$all[] | select("\(.b) \(.n)" as $id | ($p[$id] | not) or $f[$id])] as $rest
  | ($all | group_by(.b) | map({key: .[0].b, value: length}) | from_entries) as $count
  | ($rest | group_by(.b) | map(.[0].b as $b
      | if length == $count[$b] or any(.[]; .n | test("^[A-Za-z0-9_:]+$") | not)
        then {expr: "binary_id(=\($b))", more: (length < $count[$b])}
        else {expr: "(binary_id(=\($b)) & (\(map("test(=\(.n))") | join(" | "))))", more: false} end)) as $parts
  | ($parts | map(.expr) | join(" | ")) as $expr
  | (($expr | length) > 100000 or any($rest[]; .b | test("^[A-Za-z0-9_:./-]+$") | not)) as $whole
  | {all: ($all | length), rest: ($rest | length), expr: (if $whole then "" else $expr end),
     more: ($whole or any($parts[]; .more))}'

run_tests_all() { # WHY
  if [ "${NEXTEST}" = true ]; then
    run_here "workspace tests" cargo nextest run --workspace
  else
    run_here "workspace tests" cargo test --workspace
  fi
  add_line "workspace tests: this machine, all of them; $1"
}

check_tests() {
  local result why="" at rest all expr sel="${WORK}/selection.json"
  result=$(jq -r '.tests.result // ""' "${REPORT}")
  case "${result}" in
    pass) ;;
    pending) why="CI has no list of the passed tests yet" ;;
    unreadable) why=$(jq -r '.tests.note // "" | if . == "" then "its list of passed tests is unreadable" else . end' "${REPORT}") ;;
    *) why="${NO_REPORT:-CI has no list of the passed tests}" ;;
  esac
  at=$(job_link '.tests')
  if [ "${LOCAL_SUITE}" = "true" ]; then
    # The suite ran them all: which of them CI passed too needs no list from this machine.
    add_line "workspace tests: ${BEFORE_PUSH}$([ -n "${why}" ] || printf '; also %s' "${at}")"
    return 0
  fi
  NEXTEST=false
  ! cargo nextest --version > /dev/null 2>&1 || NEXTEST=true
  if [ -z "${why}" ] && [ "${NEXTEST}" = false ]; then
    why="cargo nextest isn't installed here, so they can't be compared with CI's list"
  fi
  if [ -z "${why}" ]; then
    echo "== the list of tests: cargo nextest list --workspace --message-format json" >> "${LOG}"
    if ! "${CLEAN_ENV[@]}" cargo nextest list --workspace --message-format json > "${WORK}/tests.json" 2>> "${LOG}" < /dev/null \
      || ! jq --rawfile passed "${WORK}/report/passed-tests.txt" --rawfile failed "${WORK}/report/failed-tests.txt" \
             "${REST_FILTER}" "${WORK}/tests.json" > "${sel}" 2>> "${LOG}"; then
      why="this machine's tests could not be listed, so they can't be compared with CI's list"
    fi
  fi
  if [ -n "${why}" ]; then
    run_tests_all "${why}"
    return 0
  fi
  all=$(jq -r '.all' "${sel}")
  rest=$(jq -r '.rest' "${sel}")
  if [ "${rest}" -eq 0 ]; then
    add_line "workspace tests: all ${all} in ${at}"
    return 0
  fi
  expr=$(jq -r '.expr' "${sel}")
  if [ -n "${expr}" ]; then
    run_here "workspace tests" cargo nextest run --workspace -E "${expr}"
  else
    run_here "workspace tests" cargo nextest run --workspace
  fi
  add_line "workspace tests: $((all - rest)) of ${all} in ${at}, and the ${rest} missing from CI's list on this machine$([ "$(jq -r '.more' "${sel}")" != true ] || printf ' with others, as a filter could not name them alone')"
}

check build "cargo build --workspace" cargo build --workspace
check_tests
check clippy "$(for c in ${CRATES}; do echo "cargo clippy -p ${c}"; done)" \
  cargo clippy --workspace --all-targets -- -D warnings
check format "cargo fmt" cargo fmt --all --check
if [ "$(uname -s)" = Darwin ] && [ "${LOCAL_SUITE}" != "true" ]; then
  run_here "Pipeline Scripts" .conductor/tests/run.sh
  add_line "Pipeline Scripts: this machine; macOS, CI ran it on Linux only"
else
  check "Pipeline Scripts" "pipeline script tests" .conductor/tests/run.sh
fi
check "Pipeline Base" "pipeline base tests" \
  env PIPELINE_BASE_FULL=1 .conductor/tests/run.sh test-pipeline-base.sh

# ---------------------------------------------------------------- the PR's description

# Read again: the checks above can take an hour, and a person may have edited the notes meanwhile.
read_pr
jq -r '.body // ""' <<< "${PR_JSON}" > "${WORK}/body.md" || fail "could not read the description of PR #${PR_NUMBER}"
{
  echo "${SECTION_START}"
  echo "Where the checks ran for the release commit \`${SHORT}\`:"
  echo
  printf -- '- %s\n' "${LINES[@]}"
  echo "${SECTION_END}"
} > "${WORK}/section.md"

# An earlier section goes, with the blank line put before it; the new one goes at the end of the
# release-pr-only block, or in a block of its own at the end. Every other line stays as it is.
awk -v start="${SECTION_START}" -v end="${SECTION_END}" -v open="<!-- release-pr-only -->" \
    -v close_="<!-- /release-pr-only -->" -v section="${WORK}/section.md" '
  function put(   l) { print ""; while ((getline l < section) > 0) print l }
  { line[NR] = $0; t = $0; sub(/[ \t\r]+$/, "", t); text[NR] = t }
  text[NR] == open { opened = NR; from = 0 }
  text[NR] == close_ { if (opened && !at) at = NR; from = 0 }
  text[NR] == start { from = NR; drop[NR] = 1 }
  text[NR] == end {
    drop[NR] = 1
    if (from) { for (i = from; i < NR; i++) drop[i] = 1; if (text[from - 1] == "") drop[from - 1] = 1 }
    from = 0
  }
  END {
    for (i = 1; i <= NR; i++) {
      if (i == at) put()
      if (!drop[i]) print line[i]
    }
    if (!at) { print ""; print open; put(); print close_ }
  }' "${WORK}/body.md" > "${WORK}/new.md" || fail "could not write the description of PR #${PR_NUMBER}"

if ! cmp -s "${WORK}/body.md" "${WORK}/new.md"; then
  check_text_before_post "${REPO}" "${WORK}/new.md" \
    || fail "not updating PR #${PR_NUMBER}: its description names a private registered repo (${CHECK_TEXT_MATCHES}); reword it (docs/private-names.md) and resume"
  gh_retry gh pr edit "${PR_NUMBER}" --repo "${REPO}" --body-file "${WORK}/new.md" > /dev/null \
    || fail "could not update the description of PR #${PR_NUMBER}; resume to try again"
fi

NOTE="Where the checks ran for ${SHORT}: "
SEP=""
for l in "${LINES[@]}"; do
  NOTE="${NOTE}${SEP}${l}"
  SEP=" | "
done
emit "${NOTE}"
