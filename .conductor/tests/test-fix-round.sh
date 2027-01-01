#!/usr/bin/env bash
# fix-round.sh (#4655): after the review of a head that changed, does prepare-merge's one iterate-pr
# call run? End to end against the stub gh of lib-verify-and-merge.sh and the real merge check.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.29.0 or later"

source "$(dirname "$0")/lib-verify-and-merge.sh" || exit 1

# after MARKER... — the step history once check-pr-ready emitted these markers.
after() {
  jq -nc '[{step: "check-pr-ready", markers: $ARGS.positional, context: "c"}, {step: "review-pr", markers: [], context: "c"}]' --args "$@"
}
# round MARKER [ENV=VAL...] — fix-round after check-pr-ready emitted MARKER.
round() {
  local marker="$1"
  shift
  round_with "PRIOR_CONTEXTS=$(after "$marker")" "$@"
}
round_with() {
  run_script fix-round.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" GH_RETRY_DELAYS=0 PR_NUMBER=7 DRY_RUN=false "$@"
}
# assert_round MARKERS POST_CONFLICT — exactly these markers, and nothing merge-gate would read.
assert_round() {
  assert_exit 0
  assert_no_stop_marker
  assert_jq ".markers == $1 and .post_conflict == \"$2\""
  assert_jq '[keys[] | select(. != "markers" and . != "context" and . != "post_conflict")] == []'
}
FIX='["new_head","fix_round"]'
NONE='["new_head"]'
# no_gh — a gh that records a call and fails.
no_gh() {
  rm -f "$stub/bin/gh"
  printf '#!/usr/bin/env bash\necho "$*" >> "%s/gh.called"\nexit 1\n' "$stub" > "$stub/bin/gh"
  chmod +x "$stub/bin/gh"
}
# standing FINDINGS_JSON [EXTRA_JSON] — the new commit's review ($fix) blocks with these findings.
standing() {
  echo "[$(review 1 MEMBER COMMENTED "$head" "$(review_body true)"), $(blocked_review "$fix" "$1" "${2:-}" 2 2026-01-03T00:00:00Z)]" > "$stub/reviews.json"
}

case_begin "fix-round: a head check-pr-ready read as it is needs nothing, and gh isn't called"
new_case
no_gh
for marker in pr_ready checks_pending; do
  round "$marker"
  assert_round '[]' false
done
round_with PRIOR_CONTEXTS=
assert_round '[]' false
[ ! -e "$stub/gh.called" ] || fail "gh was called: $(cat "$stub/gh.called")"

case_begin "fix-round: after a clean base merge iterate-pr always runs, and gh isn't called"
round base_merged
assert_round "$FIX" false
[ ! -e "$stub/gh.called" ] || fail "gh was called: $(cat "$stub/gh.called")"

case_begin "fix-round: the last check-pr-ready entry decides"
round_with "PRIOR_CONTEXTS=$(jq -nc '[{step: "check-pr-ready", markers: ["base_merged"]}, {step: "check-pr-ready", markers: ["pr_ready"]}]')"
assert_round '[]' false

case_begin "fix-round: a blocking finding of the review of new commits gets the round, also after a conflict"
new_commit_case
standing "[$BF1]"
round needs_rereview
assert_round "$FIX" false
assert_context_contains "1 blocking finding"
round base_conflicts
assert_round "$FIX" true
# With ask_sign_off a finding that isn't one the gate asks about is still fixed.
round needs_rereview ASK_SIGN_OFF=true
assert_round "$FIX" false

case_begin "fix-round: an All Clear review of the new head gets no round"
new_commit_case
echo "[$(review 2 MEMBER COMMENTED "$fix" "$(review_body true)")]" > "$stub/reviews.json"
round needs_rereview
assert_round "$NONE" false
round base_conflicts
assert_round "$NONE" true
assert_context_contains "no finding to fix"

case_begin "fix-round: a blocking review of an earlier commit gets no round; the recheck refuses it"
new_commit_case
echo "[$(blocked_review "$head" "[$BF1]")]" > "$stub/reviews.json"
round needs_rereview
assert_round "$NONE" false

case_begin "fix-round: only removed tests get no round when the merge gate asks a person about them (#4301)"
new_commit_case
standing "[$BF_SO]"
for marker in needs_rereview base_conflicts; do
  post=false
  [ "$marker" = needs_rereview ] || post=true
  round "$marker" ASK_SIGN_OFF=true
  assert_round "$NONE" "$post"
  assert_context_contains "the merge gate asks a person"
  round "$marker" ASK_SIGN_OFF=false
  assert_round "$FIX" "$post"
done
standing "[$BF_SO,$BF1]"
round needs_rereview ASK_SIGN_OFF=true
assert_round "$FIX" false

case_begin "fix-round: findings accepted before their file changed get no round when the merge gate asks about them (#4520)"
new_case
commit_file "$repo" src/a.rs slow "feature: a.rs"
review_head
accepted=$head
ACCEPTED='{"reviewer":"Performance","file":"src/a.rs","line":10,"severity":"warning","message":"allocates per call"}'
case_database
so_accept "$accepted" "[$ACCEPTED]"
commit_file "$repo" src/a.rs slower "fix: a.rs"
review_head
db_env
echo "[$(blocked_review "$accepted" "[$ACCEPTED]"), $(blocked_review "$head" "[$ACCEPTED]" "" 2 2026-01-03T00:00:00Z)]" > "$stub/reviews.json"
round needs_rereview "${DB_ENV[@]}" ASK_SIGN_OFF=true
assert_round "$NONE" false
assert_context_contains "the merge gate asks a person"
round needs_rereview "${DB_ENV[@]}" ASK_SIGN_OFF=false
assert_round "$FIX" false
echo "[$(blocked_review "$accepted" "[$ACCEPTED]"), $(blocked_review "$head" "[$ACCEPTED,$BF2]" "" 2 2026-01-03T00:00:00Z)]" > "$stub/reviews.json"
round needs_rereview "${DB_ENV[@]}" ASK_SIGN_OFF=true
assert_round "$FIX" false

case_begin "fix-round: findings a person accepted at the head get no round"
so_accept "$head" "[$ACCEPTED,$BF2]" 2
for marker in needs_rereview base_conflicts; do
  round "$marker" "${DB_ENV[@]}"
  assert_exit 0
  assert_jq ".markers == $NONE"
done

case_begin "fix-round: a PR that can't be read gets no round, with a warning, and no failure"
new_commit_case
standing "[$BF1]"
no_gh
round base_conflicts
assert_round "$NONE" true
assert_stderr_contains "Warning: fix-round: "
assert_stderr_contains "no fix round"
round needs_rereview PR_NUMBER=x
assert_round "$NONE" false
assert_stderr_contains "PR_NUMBER is not a number"

case_begin "fix-round: PRIOR_CONTEXTS that can't be read gets no round, and no earlier sign-off counts"
new_case
round_with "PRIOR_CONTEXTS=not json"
assert_round "$NONE" true
assert_stderr_contains "PRIOR_CONTEXTS could not be read"

case_begin "fix-round: a large history arrives as a file (#4413)"
new_commit_case
standing "[$BF1]"
big_compare "$(after needs_rereview)" round_with
assert_round "$FIX" false

finish
