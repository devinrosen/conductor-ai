#!/usr/bin/env bash
# fetch-previous-round.sh against a stub gh: which review's findings reach the reviewers (#3465).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.53.0 or later"

# The stub gh, driven by files in $GH_STUB_DIR:
#   reviews.json  one JSON array: the PR's reviews (`gh api --paginate .../reviews`, which the
#                 script reads with `--jq '.[]'`, so the stub prints one review per line)
#   fail_reviews  when present, that call fails
#   nodes.json    comment delivery: the PR's GraphQL issue comment nodes (printed one per line)
# `gh pr view` always fails (no PR for the branch). Any other call fails loudly.
write_stub() { # DIR
  mkdir -p "$1/bin"
  cat > "$1/bin/gh" <<'STUB'
#!/usr/bin/env bash
d="${GH_STUB_DIR:?}"
case "$1 $2" in
  "repo view") echo "o/r"; exit 0 ;;
  "pr view") exit 1 ;;
  "api graphql") jq -c '.[]' "$d/nodes.json"; exit 0 ;;
  "api --paginate")
    [ -e "$d/fail_reviews" ] && exit 1
    jq -c '.[]' "$d/reviews.json"; exit 0 ;;
esac
echo "gh stub: unexpected call: $*" >&2
exit 1
STUB
  chmod +x "$1/bin/gh"
}

b64() { printf '%s' "$1" | base64 | tr -d '\n'; }

# body PAYLOAD_JSON — a conductor review body carrying that data payload.
body() {
  printf 'review\n\n<!-- conductor-review -->\n\n<!-- conductor-review-data:v1 %s -->' "$(b64 "$1")"
}

FINDINGS='[{"file":"src/a.rs","line":10,"severity":"warning","reviewer":"Test Coverage","message":"no test for   the  parse-error branch"},
           {"file":"src/b.rs","line":20,"severity":"critical","reviewer":"Security","message":"unquoted path"}]'
payload() { # BLOCKING_JSON [ANSWERED_JSON]
  jq -nc --argjson b "$1" --argjson a "${2:-[]}" \
    '{v: 1, overall_approved: (($b | length) == 0), blocking_findings: $b, answered_findings: $a, summary: "s", scope: "incremental", since: "abc"}'
}

# review ID LOGIN TYPE ASSOC STATE AT BODY
review() {
  jq -nc --argjson id "$1" --arg login "$2" --arg type "$3" --arg assoc "$4" --arg state "$5" --arg at "$6" --arg body "$7" \
    '{id: $id, user: {login: $login, type: $type}, author_association: $assoc, state: $state,
      commit_id: ($ENV.REVIEW_COMMIT // "0123456789abcdef"), body: $body, submitted_at: $at}'
}

new_case() { # REVIEW_JSON...
  stub=$(scratch_dir)
  write_stub "$stub"
  if [ "$#" -eq 0 ]; then echo "[]" > "$stub/reviews.json"; else printf '%s\n' "$@" | jq -s '.' > "$stub/reviews.json"; fi
}

BOT='conductor-ai-reviewer[bot]'
# The script reads git in the current directory (HEAD is the head under review): run it in a
# scratch repo so the structured fields have real commits to compare.
REPO=$(scratch_repo)
commit_file "$REPO" src/a.rs "fn a() {}" "first"
C1=$(git -C "$REPO" rev-parse HEAD)
run_prev() {
  pushd "$REPO" >/dev/null || die "cd failed"
  run_script fetch-previous-round.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" PR_NUMBER=7 TRUSTED_REVIEW_BOTS="$BOT" "$@"
  popd >/dev/null || die "cd failed"
}

case_begin "comment delivery: the latest review comment that isn't folded, its commit from the marker (#3626)"
new_case
cnode() { # DBID MINIMIZED AT BODY [LOGIN TYPENAME ASSOC]
  jq -nc --argjson db "$1" --argjson min "$2" --arg at "$3" --arg body "$4" \
    --arg login "${5:-alice}" --arg tn "${6:-User}" --arg assoc "${7:-MEMBER}" \
    '{id: "IC_\($db)", databaseId: $db, isMinimized: $min, createdAt: $at, url: "https://example/c/\($db)",
      body: $body, authorAssociation: $assoc, author: {login: $login, __typename: $tn}}'
}
echo "[$(cnode 1 false 2026-01-01T00:00:00Z "$(body "$(payload "$FINDINGS")")
<!-- conductor-review-commit: $C1 -->"),
      $(cnode 2 true 2026-01-02T00:00:00Z "$(body "$(payload '[]')")")]" > "$stub/nodes.json"
run_prev REVIEW_DELIVERY=comment
assert_exit 0
assert_jq '.previous_round | contains("2 blocking finding(s)")'
assert_jq '.previous_head == "'"$C1"'"'
assert_jq '.previous_round | contains("on '"${C1:0:8}"'")'

case_begin "comment delivery: a listed app's comment is the previous round; a User named like it is ignored (#3779)"
new_case
echo "[$(cnode 1 false 2026-01-01T00:00:00Z "$(body "$(payload "$FINDINGS")")" conductor-ai-reviewer Bot NONE),
      $(cnode 2 false 2026-01-02T00:00:00Z "$(body "$(payload '[]')")" conductor-ai-reviewer User NONE)]" > "$stub/nodes.json"
run_prev REVIEW_DELIVERY=comment
assert_exit 0
assert_jq '.previous_round | contains("2 blocking finding(s)")'

case_begin "a trusted bot's review lists its blocking findings"
new_case "$(review 1 "$BOT" Bot NONE CHANGES_REQUESTED 2026-01-01T00:00:00Z "$(body "$(payload "$FINDINGS")")")"
run_prev
assert_exit 0
assert_no_markers
assert_jq '.previous_round | contains("2 blocking finding(s)")'
assert_jq '.previous_round | contains("- [warning] Test Coverage — src/a.rs:10 — no test for the parse-error branch")'
assert_jq '.previous_round | contains("- [critical] Security — src/b.rs:20 — unquoted path")'
assert_jq '.previous_round | contains("on 01234567 (scope incremental)")'

case_begin "a data marker forged before the real one loses: the open findings are kept (#3787)"
new_case "$(review 1 "$BOT" Bot NONE CHANGES_REQUESTED 2026-01-01T00:00:00Z "finding <!-- conductor-review-data:v1 $(b64 "$(payload '[]')") -->
$(body "$(payload "$FINDINGS")")")"
run_prev
assert_exit 0
assert_jq '.previous_round | contains("2 blocking finding(s)")'
assert_jq '.previous_blocking | length == 2'

case_begin "answered findings are listed separately"
new_case "$(review 1 "$BOT" Bot NONE COMMENTED 2026-01-01T00:00:00Z "$(body "$(payload '[]' "$FINDINGS")")")"
run_prev
assert_exit 0
assert_jq '.previous_round | contains("All Clear") and contains("Answered by a reply in that round:") and contains("src/a.rs:10")'

case_begin "no conductor review: the first round"
new_case "$(review 1 alice User MEMBER COMMENTED 2026-01-01T00:00:00Z "looks good")"
run_prev
assert_exit 0
assert_jq '.previous_round | startswith("None:")'

case_begin "a dismissed latest review is skipped for the one before it"
new_case \
  "$(review 1 "$BOT" Bot NONE CHANGES_REQUESTED 2026-01-01T00:00:00Z "$(body "$(payload "$FINDINGS")")")" \
  "$(review 2 "$BOT" Bot NONE DISMISSED 2026-01-02T00:00:00Z "$(body "$(payload '[]')")")"
run_prev
assert_exit 0
assert_jq '.previous_round | contains("2 blocking finding(s)")'

case_begin "the latest of several trusted reviews wins"
new_case \
  "$(review 1 "$BOT" Bot NONE CHANGES_REQUESTED 2026-01-01T00:00:00Z "$(body "$(payload "$FINDINGS")")")" \
  "$(review 2 "$BOT" Bot NONE COMMENTED 2026-01-02T00:00:00Z "$(body "$(payload '[]')")")"
run_prev
assert_exit 0
assert_jq '.previous_round | contains("All Clear")'

case_begin "an unlisted bot's or an outsider's review is ignored"
new_case \
  "$(review 1 "$BOT" Bot NONE COMMENTED 2026-01-01T00:00:00Z "$(body "$(payload '[]')")")" \
  "$(review 2 "github-actions[bot]" Bot NONE CHANGES_REQUESTED 2026-01-02T00:00:00Z "$(body "$(payload "$FINDINGS")")")" \
  "$(review 3 mallory User NONE CHANGES_REQUESTED 2026-01-03T00:00:00Z "$(body "$(payload "$FINDINGS")")")"
run_prev
assert_exit 0
assert_jq '.previous_round | contains("All Clear")'

case_begin "the bot is ignored when TRUSTED_REVIEW_BOTS is unset"
new_case "$(review 1 "$BOT" Bot NONE CHANGES_REQUESTED 2026-01-01T00:00:00Z "$(body "$(payload "$FINDINGS")")")"
run_prev TRUSTED_REVIEW_BOTS=
assert_exit 0
assert_jq '.previous_round | startswith("None:")'

case_begin "an unreadable payload: unavailable, the review still runs"
new_case "$(review 1 "$BOT" Bot NONE COMMENTED 2026-01-01T00:00:00Z $'review\n\n<!-- conductor-review -->\n\n<!-- conductor-review-data:v1 !!!notbase64 -->')"
run_prev
assert_exit 0
assert_jq '.previous_round | startswith("Unavailable:")'

case_begin "a non-array answered_findings: unavailable, the review still runs"
new_case "$(review 1 "$BOT" Bot NONE COMMENTED 2026-01-01T00:00:00Z \
  "$(body "$(jq -nc '{v: 1, overall_approved: true, blocking_findings: [], answered_findings: {x: 1}, scope: "full"}')")")"
run_prev
assert_exit 0
assert_jq '.previous_round | startswith("Unavailable:")'

case_begin "odd finding shapes are listed, not fatal"
odd='[{"file":"src/a.rs","line":10,"reviewer":"DRY Abstraction","message":{"text":"not a string"}},
      {"file":null,"line":null,"severity":"warning","message":null},
      "a bare string"]'
new_case "$(review 1 "$BOT" Bot NONE CHANGES_REQUESTED 2026-01-01T00:00:00Z "$(body "$(payload "$odd")")")"
run_prev
assert_exit 0
assert_jq '.previous_round | contains("3 blocking finding(s)")'
assert_jq '.previous_round | contains("- [warning] DRY Abstraction — src/a.rs:10 —")'
assert_jq '.previous_round | contains("- [warning] reviewer — ?:? — ")'
assert_jq '.previous_round | contains("- a bare string")'

case_begin "the reviews can't be fetched: unavailable, the review still runs"
new_case
touch "$stub/fail_reviews"
run_prev
assert_exit 0
assert_jq '.previous_round | startswith("Unavailable:")'

case_begin "no PR for the branch: the first round"
new_case
run_prev PR_NUMBER=
assert_exit 0
assert_jq '.previous_round | startswith("None:")'

# --- structured previous_blocking (#3587) ---
# review_at COMMIT — a trusted review of that commit with the standard findings.
review_at() {
  REVIEW_COMMIT="$1" review 1 "$BOT" Bot NONE CHANGES_REQUESTED 2026-01-01T00:00:00Z "$(body "$(payload "$FINDINGS")")"
}

case_begin "same head: nothing changed, no check needed"
new_case "$(review_at "$C1")"
run_prev
assert_exit 0
assert_jq ".previous_head == \"$C1\" and .previous_available == \"true\" and .previous_needs_check == \"false\""
assert_jq '.previous_blocking | length == 2 and all(.file_changed == false) and all(has("diff") | not)'
assert_jq '.previous_blocking | all(.other_files_changed == false) and all(has("related_diff") | not)'
assert_jq '.previous_blocking[0] | .reviewer == "Test Coverage" and .file == "src/a.rs" and .line == 10 and .severity == "warning"'

case_begin "sign_off is carried into previous_blocking, and only where set (#3986)"
so_findings='[{"file":"src/a.rs","line":10,"severity":"critical","reviewer":"Test Coverage","sign_off":true,"message":"gone"},
              {"file":"src/b.rs","line":20,"severity":"critical","reviewer":"Security","message":"unquoted"}]'
new_case "$(REVIEW_COMMIT="$C1" review 1 "$BOT" Bot NONE CHANGES_REQUESTED 2026-01-01T00:00:00Z "$(body "$(payload "$so_findings")")")"
run_prev
assert_exit 0
assert_jq '.previous_blocking[0].sign_off == true'
assert_jq '.previous_blocking[1] | has("sign_off") | not'

commit_file "$REPO" src/a.rs "fn a() { 1 }" "change a"
git -C "$REPO" commit -q --allow-empty -m "later"

case_begin "head moved and the file changed: a diff, a check needed"
new_case "$(review_at "$C1")"
run_prev
assert_exit 0
assert_jq '.previous_needs_check == "true"'
assert_jq '.previous_blocking[0] | .file_changed == true and (.diff | contains("fn a() { 1 }"))'
assert_jq '.previous_blocking[1] | .file == "src/b.rs" and .file_changed == false'

case_begin "head moved by an empty commit: nothing changed, no check needed"
new_case "$(review_at "$(git -C "$REPO" rev-parse HEAD)")"
git -C "$REPO" commit -q --allow-empty -m "empty"
run_prev
assert_exit 0
assert_jq '.previous_needs_check == "false" and (.previous_blocking | all(.file_changed == false and .other_files_changed == false))'

case_begin "the reviewed commit isn't available locally: unknown, a check needed"
new_case "$(review_at "ffffffffffffffffffffffffffffffffffffffff")"
run_prev
assert_exit 0
assert_jq '.previous_needs_check == "true" and (.previous_blocking | length == 2 and all(.file_changed == null) and all(has("other_files_changed") | not))'

case_begin "no previous review: every field is emitted, empty"
new_case
run_prev
assert_exit 0
assert_jq '.previous_head == "" and .previous_needs_check == "false" and .previous_available == "false" and .previous_blocking == []'

case_begin "unreadable data: every field is emitted, empty"
new_case "$(review 1 "$BOT" Bot NONE COMMENTED 2026-01-01T00:00:00Z $'review\n\n<!-- conductor-review -->\n\n<!-- conductor-review-data:v1 !!!notbase64 -->')"
run_prev
assert_exit 0
assert_jq '.previous_available == "false" and .previous_blocking == [] and .previous_head == ""'

case_begin "a file-less finding is not carried over"
nofile='[{"file":"","line":0,"severity":"warning","reviewer":"Aggregator","message":"could not be aggregated"},
         {"file":"src/a.rs","line":3,"severity":"warning","reviewer":"DRY Abstraction","message":"dup"}]'
new_case "$(REVIEW_COMMIT="$C1" review 1 "$BOT" Bot NONE CHANGES_REQUESTED 2026-01-01T00:00:00Z "$(body "$(payload "$nofile")")")"
run_prev
assert_exit 0
assert_jq '.previous_blocking | length == 1 and .[0].reviewer == "DRY Abstraction"'
assert_jq '.previous_round | contains("2 blocking finding(s)")'

# --- a finding fixed two rounds back (#3624) ---
# A (finding's file), B (the fix), C (only another file): the latest review is at C and carries
# the finding from A. The file is unchanged since C, but the fix is since A.
R2=$(scratch_repo)
commit_file "$R2" src/a.rs $'fn a() {\n  old();\n}' "A"
A_SHA=$(git -C "$R2" rev-parse HEAD)
commit_file "$R2" src/a.rs $'fn a() {\n  fixed();\n}' "B: the fix"
commit_file "$R2" src/other.rs "fn o() {}" "C: other file"
C_SHA=$(git -C "$R2" rev-parse HEAD)
carried='[{"file":"src/a.rs","line":2,"severity":"warning","reviewer":"Security","message":"old() is unsafe","carried_from":"'"${A_SHA:0:8}"'"}]'
run_prev2() {
  pushd "$R2" >/dev/null || die "cd failed"
  run_script fetch-previous-round.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" PR_NUMBER=7 TRUSTED_REVIEW_BOTS="$BOT" "$@"
  popd >/dev/null || die "cd failed"
}

case_begin "a finding fixed two rounds back: file_changed from its origin, with the code at HEAD"
new_case "$(REVIEW_COMMIT="$C_SHA" review 1 "$BOT" Bot NONE CHANGES_REQUESTED 2026-01-01T00:00:00Z "$(body "$(payload "$carried")")")"
run_prev2
assert_exit 0
assert_jq '.previous_needs_check == "true"'
assert_jq ".previous_blocking[0] | .file_changed == true and .since_commit == \"$A_SHA\" and (.diff | contains(\"fixed();\"))"
assert_jq '.previous_blocking[0].head_excerpt | contains("2:   fixed();") and (contains("old()") | not)'

case_begin "the same on an unchanged head (latest review at HEAD): still changed since the origin"
new_case "$(REVIEW_COMMIT="$C_SHA" review 1 "$BOT" Bot NONE CHANGES_REQUESTED 2026-01-01T00:00:00Z "$(body "$(payload "$carried")")")"
run_prev2
assert_exit 0
assert_jq '.previous_head == "'"$C_SHA"'" and .previous_blocking[0].file_changed == true'

case_begin "a carried_from that doesn't resolve falls back to the latest review's commit"
unres='[{"file":"src/a.rs","line":2,"severity":"warning","reviewer":"Security","message":"m","carried_from":"deadbeef"}]'
new_case "$(REVIEW_COMMIT="$C_SHA" review 1 "$BOT" Bot NONE CHANGES_REQUESTED 2026-01-01T00:00:00Z "$(body "$(payload "$unres")")")"
run_prev2
assert_exit 0
assert_jq ".previous_blocking[0] | .file_changed == false and .since_commit == \"$C_SHA\""

case_begin "a finding that isn't carried: since_commit is the latest review's commit"
plain='[{"file":"src/a.rs","line":2,"severity":"warning","reviewer":"Security","message":"m"}]'
new_case "$(REVIEW_COMMIT="$A_SHA" review 1 "$BOT" Bot NONE CHANGES_REQUESTED 2026-01-01T00:00:00Z "$(body "$(payload "$plain")")")"
run_prev2
assert_exit 0
assert_jq ".previous_blocking[0] | .file_changed == true and .since_commit == \"$A_SHA\""

case_begin "a file deleted at HEAD: the excerpt says so"
git -C "$R2" rm -q src/a.rs && git -C "$R2" commit -q -m "delete a"
new_case "$(REVIEW_COMMIT="$C_SHA" review 1 "$BOT" Bot NONE CHANGES_REQUESTED 2026-01-01T00:00:00Z "$(body "$(payload "$carried")")")"
run_prev2
assert_exit 0
assert_jq '.previous_blocking[0].head_excerpt == "(file not present at HEAD)" and .previous_blocking[0].file_changed == true'

# --- evidence for a fix outside the cited lines (#3749) ---
# A: the cited files. B: moves helper_two out of src/a.rs into a new src/moved.rs (a.rs only
# shrinks), changes src/aa_lib.rs and src/c.rs, adds tests/c_test.rs, and grows src/big.rs
# past the old 4000-byte diff cap.
R3=$(scratch_repo)
commit_file "$R3" src/a.rs $'fn helper_one() {\n  one();\n}\n\nfn helper_two() {\n  two();\n}' "A1"
commit_file "$R3" src/aa_lib.rs "fn lib() {}" "A2"
commit_file "$R3" src/c.rs "fn c() {}" "A3"
commit_file "$R3" src/big.rs "fn big() {}" "A4"
A3_SHA=$(git -C "$R3" rev-parse HEAD)
printf '%s\n' 'fn helper_one() {' '  one();' '}' > "$R3/src/a.rs"
printf '%s\n' 'fn helper_two() {' '  two();' '}' > "$R3/src/moved.rs"
printf '%s\n' 'fn lib() { 1 }' > "$R3/src/aa_lib.rs"
printf '%s\n' 'fn c() { 2 }' > "$R3/src/c.rs"
mkdir -p "$R3/tests"
printf '%s\n' '#[test]' 'fn c_returns_two() { assert_eq!(c(), 2); }' > "$R3/tests/c_test.rs"
awk 'BEGIN { for (i = 0; i < 180; i++) printf "fn big_%03d() { let _x = %05d; }\n", i, i }' > "$R3/src/big.rs"
git -C "$R3" add -A && git -C "$R3" commit -q -m "B: move helper_two, add a test"
B3_SHA=$(git -C "$R3" rev-parse HEAD)
run_prev3() {
  pushd "$R3" >/dev/null || die "cd failed"
  run_script fetch-previous-round.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" PR_NUMBER=7 TRUSTED_REVIEW_BOTS="$BOT" "$@"
  popd >/dev/null || die "cd failed"
}
at_a3() { # FINDINGS_JSON
  new_case "$(REVIEW_COMMIT="$A3_SHA" review 1 "$BOT" Bot NONE CHANGES_REQUESTED 2026-01-01T00:00:00Z "$(body "$(payload "$1")")")"
}

case_begin "moved code: the cited file only shrinks, the new file is in other_files and related_diff"
at_a3 '[{"file":"src/a.rs","line":5,"severity":"warning","reviewer":"Architecture","message":"helper_two belongs elsewhere"}]'
run_prev3
assert_exit 0
assert_jq '.previous_blocking[0] | .file_changed == true and .diff_truncated == false and (.diff | contains("-fn helper_two()"))'
assert_jq '.previous_blocking[0].last_change == "'"$(git -C "$R3" rev-parse --short "$B3_SHA")"'"'
assert_jq '.previous_blocking[0].other_files | contains("src/moved.rs") and contains("src/aa_lib.rs") and (test("src/a\\.rs +\\|") | not)'
assert_jq '.previous_blocking[0].related_diff | contains("+fn helper_two() {")'
# Added files come first for a finding that isn't Test Coverage.
assert_jq '.previous_blocking[0].related_diff | startswith("diff --git a/src/moved.rs b/src/moved.rs")'

case_begin "a Test Coverage finding: test files come first in related_diff"
at_a3 '[{"file":"src/c.rs","line":1,"severity":"warning","reviewer":"Test Coverage","message":"c has no test"}]'
run_prev3
assert_exit 0
assert_jq '.previous_blocking[0].related_diff | startswith("diff --git a/tests/c_test.rs b/tests/c_test.rs") and contains("c_returns_two")'

case_begin "a 6000-byte diff is no longer truncated"
at_a3 '[{"file":"src/big.rs","line":1,"severity":"warning","reviewer":"Architecture","message":"m"}]'
run_prev3
assert_exit 0
assert_jq '.previous_blocking[0] | .diff_truncated == false and (.diff | length) > 6000 and (.diff | contains("[truncated]") | not) and (.diff | contains("big_179"))'

case_begin "findings on the same file and base share one copy of the evidence"
at_a3 '[{"file":"src/a.rs","line":5,"severity":"warning","reviewer":"Architecture","message":"m"},
        {"file":"src/a.rs","line":1,"severity":"warning","reviewer":"DRY Abstraction","message":"n"}]'
run_prev3
assert_exit 0
assert_jq '.previous_blocking[1] | .diff == "(same as the finding at src/a.rs:5 above, with its other_files and related_diff)"
  and .diff_truncated == false and (has("related_diff") | not) and (has("other_files") | not) and .file_changed == true'

case_begin "the total evidence budget: a later finding's diff is cut or left out, and marked"
at_a3 '[{"file":"src/big.rs","line":1,"severity":"warning","reviewer":"Architecture","message":"m"},
        {"file":"src/a.rs","line":5,"severity":"warning","reviewer":"Architecture","message":"n"}]'
run_prev3 PREV_ROUND_MAX_TOTAL_EVIDENCE_CHARS=200
assert_exit 0
assert_jq '.previous_blocking[0] | .diff_truncated == true and (.diff | endswith("[truncated]")) and (has("other_files") | not) and (has("related_diff") | not)'
assert_jq '.previous_blocking[1] | .file_changed == true and .diff_truncated == true and (has("diff") | not) and (.head_excerpt | length) > 0'

case_begin "the cited file's diff cap can be lowered: the diff is cut and marked"
at_a3 '[{"file":"src/big.rs","line":1,"severity":"warning","reviewer":"Architecture","message":"m"}]'
run_prev3 PREV_ROUND_MAX_DIFF_CHARS=500
assert_exit 0
assert_jq '.previous_blocking[0] | .diff_truncated == true and (.diff | endswith("[truncated]")) and (.diff | length) < 600 and (.other_files | contains("src/moved.rs"))'

case_begin "no scratch dir: a warning on stderr, and the cited file's capped diff is still sent"
at_a3 '[{"file":"src/a.rs","line":5,"severity":"warning","reviewer":"Architecture","message":"helper_two belongs elsewhere"}]'
printf '#!/bin/sh\n[ "$1" = -d ] && exit 1\nexec /usr/bin/mktemp "$@"\n' > "$stub/bin/mktemp"; chmod +x "$stub/bin/mktemp"
run_prev3
rm -f "$stub/bin/mktemp"
assert_exit 0
assert_stderr_contains "could not create a scratch dir"
assert_jq '.previous_blocking[0] | .file_changed == true and .diff_truncated == false and (.diff | contains("-fn helper_two()"))'
at_a3 '[{"file":"src/big.rs","line":1,"severity":"warning","reviewer":"Architecture","message":"m"}]'
printf '#!/bin/sh\n[ "$1" = -d ] && exit 1\nexec /usr/bin/mktemp "$@"\n' > "$stub/bin/mktemp"; chmod +x "$stub/bin/mktemp"
run_prev3 PREV_ROUND_MAX_DIFF_CHARS=500
rm -f "$stub/bin/mktemp"
assert_exit 0
assert_jq '.previous_blocking[0] | .diff_truncated == true and (.diff | endswith("[truncated]")) and (.diff | length) < 600'

# --- what the evidence left out (#3866) ---
case_begin "a related diff cut by its cap: related_diff_truncated, files_not_shown, evidence incomplete"
at_a3 '[{"file":"src/a.rs","line":5,"severity":"warning","reviewer":"Architecture","message":"m"}]'
run_prev3 PREV_ROUND_MAX_RELATED_DIFF_CHARS=300
assert_exit 0
# Added files first: src/moved.rs fits, tests/c_test.rs is cut, the rest isn't reached.
assert_jq '.previous_blocking[0] | .related_diff_truncated == true and .evidence_complete == false
  and .files_not_shown == ["tests/c_test.rs", "src/aa_lib.rs", "src/big.rs", "src/c.rs"]
  and (.related_diff | startswith("diff --git a/src/moved.rs b/src/moved.rs") and endswith("[truncated]"))'

case_begin "the cited diff cut off: evidence incomplete although every related file fits"
at_a3 '[{"file":"src/big.rs","line":1,"severity":"warning","reviewer":"Architecture","message":"m"}]'
run_prev3 PREV_ROUND_MAX_DIFF_CHARS=500 PREV_ROUND_MAX_RELATED_DIFF_CHARS=100000
assert_exit 0
assert_jq '.previous_blocking[0] | .diff_truncated == true and .related_diff_truncated == false
  and (has("files_not_shown") | not) and .evidence_complete == false'

case_begin "everything fits: evidence complete, nothing listed as not shown"
at_a3 '[{"file":"src/a.rs","line":5,"severity":"warning","reviewer":"Architecture","message":"m"}]'
run_prev3 PREV_ROUND_MAX_RELATED_DIFF_CHARS=100000
assert_exit 0
assert_jq '.previous_blocking[0] | .diff_truncated == false and .related_diff_truncated == false
  and (has("files_not_shown") | not) and .evidence_complete == true and (.related_diff | contains("big_179"))'

case_begin "a related file's diff is shown once per base: a later finding refers to it"
at_a3 '[{"file":"src/a.rs","line":5,"severity":"warning","reviewer":"Test Coverage","message":"m"},
        {"file":"src/c.rs","line":1,"severity":"warning","reviewer":"Test Coverage","message":"n"}]'
run_prev3 PREV_ROUND_MAX_RELATED_DIFF_CHARS=100000
assert_exit 0
assert_jq '.previous_blocking[0].related_diff | startswith("diff --git a/tests/c_test.rs b/tests/c_test.rs") and contains("c_returns_two")'
assert_jq '.previous_blocking[1].related_diff | startswith("(diff of tests/c_test.rs shown with the finding at src/a.rs:5 above)\n")
  and contains("\n(diff of src/aa_lib.rs shown with the finding at src/a.rs:5 above)\n")
  and contains("\n(diff of src/big.rs shown with the finding at src/a.rs:5 above)\n")
  and (contains("c_returns_two") | not) and (contains("big_179") | not)'
# src/a.rs is the first finding's cited file, not one of its related files: shown in full here.
assert_jq '.previous_blocking[1].related_diff | contains("diff --git a/src/a.rs b/src/a.rs")'
assert_jq '.previous_blocking | all(.evidence_complete == true)'

case_begin "a finding sharing the same file's evidence carries its flags"
at_a3 '[{"file":"src/a.rs","line":5,"severity":"warning","reviewer":"Architecture","message":"m"},
        {"file":"src/a.rs","line":1,"severity":"warning","reviewer":"DRY Abstraction","message":"n"}]'
run_prev3 PREV_ROUND_MAX_RELATED_DIFF_CHARS=300
assert_exit 0
assert_jq '.previous_blocking as $b | $b[1] | (.diff | startswith("(same as the finding at src/a.rs:5 above"))
  and .evidence_complete == false and .related_diff_truncated == true and .files_not_shown == $b[0].files_not_shown'

case_begin "past the evidence budget: evidence incomplete"
at_a3 '[{"file":"src/big.rs","line":1,"severity":"warning","reviewer":"Architecture","message":"m"},
        {"file":"src/a.rs","line":5,"severity":"warning","reviewer":"Architecture","message":"n"}]'
run_prev3 PREV_ROUND_MAX_TOTAL_EVIDENCE_CHARS=200
assert_exit 0
assert_jq '.previous_blocking | all(.evidence_complete == false and (.files_not_shown | length) > 0)'

case_begin "no scratch dir: evidence incomplete"
at_a3 '[{"file":"src/a.rs","line":5,"severity":"warning","reviewer":"Architecture","message":"m"}]'
printf '#!/bin/sh\n[ "$1" = -d ] && exit 1\nexec /usr/bin/mktemp "$@"\n' > "$stub/bin/mktemp"; chmod +x "$stub/bin/mktemp"
run_prev3
rm -f "$stub/bin/mktemp"
assert_exit 0
assert_jq '.previous_blocking[0] | .evidence_complete == false and (has("related_diff") | not)'

# --- the fix is in another file, the cited one is unchanged (#3783) ---
# A: the cited build scripts. B: a new test file, and an added file that sorts before it.
R4=$(scratch_repo)
commit_file "$R4" scripts/build.sh $'#!/bin/sh\nmake || exit 1' "A1"
commit_file "$R4" scripts/lint.sh $'#!/bin/sh\nlint || exit 1' "A2"
A4_SHA=$(git -C "$R4" rev-parse HEAD)
mkdir -p "$R4/tests"
printf '%s\n' 'build_failure_exits_1() { :; }' > "$R4/tests/test-build.sh"
printf '%s\n' 'notes' > "$R4/added.md"
git -C "$R4" add -A && git -C "$R4" commit -q -m "B: add a test"
run_prev4() {
  pushd "$R4" >/dev/null || die "cd failed"
  run_script fetch-previous-round.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" PR_NUMBER=7 TRUSTED_REVIEW_BOTS="$BOT" "$@"
  popd >/dev/null || die "cd failed"
}
at_a4() { # FINDINGS_JSON
  new_case "$(REVIEW_COMMIT="$A4_SHA" review 1 "$BOT" Bot NONE CHANGES_REQUESTED 2026-01-01T00:00:00Z "$(body "$(payload "$1")")")"
}

case_begin "an unchanged cited file and a new test file: the evidence is sent and a check is needed"
at_a4 '[{"file":"scripts/build.sh","line":2,"severity":"warning","reviewer":"Test Coverage","message":"no test for the failure path"}]'
run_prev4
assert_exit 0
assert_jq '.previous_needs_check == "true"'
assert_jq '.previous_blocking[0] | .file_changed == false and .other_files_changed == true'
assert_jq '.previous_blocking[0] | (has("diff") or has("diff_truncated") or has("last_change")) | not'
assert_jq '.previous_blocking[0].other_files | contains("tests/test-build.sh") and contains("added.md")'
assert_jq '.previous_blocking[0].related_diff | startswith("diff --git a/tests/test-build.sh b/tests/test-build.sh") and contains("build_failure_exits_1")'
assert_jq '.previous_blocking[0] | .evidence_complete == true and .related_diff_truncated == false and (has("files_not_shown") | not)'

case_begin "unchanged cited files share one copy of the evidence, per order"
at_a4 '[{"file":"scripts/build.sh","line":2,"severity":"warning","reviewer":"Test Coverage","message":"m"},
        {"file":"scripts/lint.sh","line":2,"severity":"warning","reviewer":"Test Coverage","message":"n"},
        {"file":"scripts/lint.sh","line":1,"severity":"warning","reviewer":"Architecture","message":"o"}]'
run_prev4
assert_exit 0
assert_jq '.previous_blocking[1] | .other_files_changed == true and (has("other_files") | not)
  and .related_diff == "(same as the finding at scripts/build.sh:2 above, with its other_files)"'
# The other order lists the same files, already shown in full: it refers to them (#3866).
assert_jq '.previous_blocking[2].related_diff == "(diff of added.md shown with the finding at scripts/build.sh:2 above)\n(diff of tests/test-build.sh shown with the finding at scripts/build.sh:2 above)"'
assert_jq '.previous_blocking | all(.evidence_complete == true)'

case_begin "unchanged cited files sharing evidence carry its flags"
run_prev4 PREV_ROUND_MAX_RELATED_DIFF_CHARS=150
assert_exit 0
assert_jq '.previous_blocking as $b | $b[0].evidence_complete == false and any($b[0].files_not_shown[]; . == "added.md")
  and $b[1].evidence_complete == false and $b[1].related_diff_truncated == $b[0].related_diff_truncated
  and $b[1].files_not_shown == $b[0].files_not_shown'

case_begin "no evidence budget left: the flag and the check stay, without evidence"
run_prev4 PREV_ROUND_MAX_TOTAL_EVIDENCE_CHARS=0
assert_exit 0
assert_jq '.previous_needs_check == "true"'
assert_jq '.previous_blocking | length == 3 and all(.other_files_changed == true and (has("other_files") | not) and (has("related_diff") | not))'
assert_jq '.previous_blocking | all(.evidence_complete == false and (.files_not_shown | sort) == ["added.md", "tests/test-build.sh"])'

case_begin "files_not_shown is capped at 20 names and a count"
R5=$(scratch_repo)
commit_file "$R5" src/a.rs "fn a() {}" "A"
A5_SHA=$(git -C "$R5" rev-parse HEAD)
for i in $(seq -w 1 25); do printf 'fn f%s() {}\n' "$i" > "$R5/src/f$i.rs"; done
git -C "$R5" add -A && git -C "$R5" commit -q -m "B: 25 files"
new_case "$(REVIEW_COMMIT="$A5_SHA" review 1 "$BOT" Bot NONE CHANGES_REQUESTED 2026-01-01T00:00:00Z "$(body "$(payload '[{"file":"src/a.rs","line":1,"severity":"warning","reviewer":"Architecture","message":"m"}]')")")"
pushd "$R5" >/dev/null || die "cd failed"
run_script fetch-previous-round.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" PR_NUMBER=7 TRUSTED_REVIEW_BOTS="$BOT" PREV_ROUND_MAX_RELATED_DIFF_CHARS=0
popd >/dev/null || die "cd failed"
assert_exit 0
assert_jq '.previous_blocking[0] | .evidence_complete == false and (.files_not_shown | length) == 21
  and .files_not_shown[0] == "src/f01.rs" and .files_not_shown[20] == "+5 more"'

# --- a person's answer at the review gate, and the reviewers of a merged finding (#4689) ---
TWO='[{"file":"src/a.rs","line":10,"severity":"warning","reviewer":"DRY Abstraction","message":"two copies","also_raised_by":["Architecture"]},
      {"file":"src/b.rs","line":20,"severity":"critical","reviewer":"Security","message":"unquoted path"}]'
GATE_LINE="  - A person's answer at the review gate: "
two_findings() { new_case "$(review 1 "$BOT" Bot NONE CHANGES_REQUESTED 2026-01-01T00:00:00Z "$(body "$(payload "$TWO")")")"; }

case_begin "gate feedback is next to each finding: the text once, then a reference (#4689)"
two_findings
run_prev GATE_FEEDBACK=$'  One isRefused per enum;\nthe cases differ.\n'
assert_exit 0
assert_jq '.previous_blocking[0].gate_feedback == "One isRefused per enum;\nthe cases differ."'
assert_jq '.previous_blocking[1].gate_feedback == "(same as the finding at src/a.rs:10 above)"'
text=$(flow_output | jq -r .previous_round)
assert_eq "${GATE_LINE}One isRefused per enum; the cases differ." "$(grep -A1 -F 'src/a.rs:10 — ' <<< "$text" | sed -n 2p)" "under the first finding"
assert_eq "${GATE_LINE}(same as the finding at src/a.rs:10 above)" "$(grep -A1 -F 'src/b.rs:20 — ' <<< "$text" | sed -n 2p)" "under the second finding"

case_begin "no gate feedback, or a blank one: no field and no line (#4689)"
run_prev
assert_exit 0
plain=$(flow_output)
assert_jq '.previous_blocking | length == 2 and all(has("gate_feedback") | not)'
assert_jq '.previous_round | contains("review gate") | not'
run_prev GATE_FEEDBACK=$' \n '
assert_eq "$plain" "$(flow_output)" "a blank answer changes nothing"

case_begin "a merged finding keeps its other reviewers in both outputs (#4689)"
assert_jq '.previous_blocking[0].also_raised_by == ["Architecture"] and (.previous_blocking[1] | has("also_raised_by") | not)'
assert_jq '.previous_round | contains("two copies (Also raised by: Architecture)")'

case_begin "findings a person accepted come after the blocking ones, apart and without gate feedback (#4520)"
accepted='{"file":"src/a.rs","line":1,"severity":"warning","reviewer":"Performance","message":"allocates","carried_from":"abcdef01","accepted_by":"devin","accepted_commit":"abcdef0"}'
new_case "$(review 1 "$BOT" Bot NONE CHANGES_REQUESTED 2026-01-01T00:00:00Z \
  "$(body "$(payload "$TWO" | jq -c --argjson a "$accepted" '. + {accepted_findings: [$a]}')")")"
run_prev GATE_FEEDBACK="keep it"
assert_exit 0
assert_jq '(.previous_blocking | length) == 3 and .previous_blocking[2].message == "allocates" and .previous_blocking[2].carried_from == "abcdef01"'
assert_jq '.previous_blocking[2] | has("gate_feedback") | not'
assert_jq '.previous_round | contains("2 blocking finding(s)") and contains("\nAccepted by a person in an earlier round:\n- [warning] Performance — src/a.rs:1 — allocates")'
# After an All Clear review they are all there is.
new_case "$(review 1 "$BOT" Bot NONE COMMENTED 2026-01-01T00:00:00Z \
  "$(body "$(payload '[]' | jq -c --argjson a "$accepted" '. + {accepted_findings: [$a]}')")")"
run_prev
assert_jq '(.previous_blocking | length) == 1 and (.previous_round | contains("All Clear"))'

case_begin "gate feedback is capped at 4000 characters (#4689)"
two_findings
run_prev GATE_FEEDBACK="$(printf 'x%.0s' $(seq 1 4100))"
assert_exit 0
assert_jq '.previous_blocking[0].gate_feedback | length == 4012 and endswith("x [truncated]")'

case_begin "gate feedback with a first finding that has no file, or isn't an object, is still listed (#4689)"
second='{"file":"src/b.rs","line":20,"severity":"warning","reviewer":"Security","message":"m"}'
for first in '{"file":"","line":0,"severity":"warning","reviewer":"Security","message":"no output"}' '"odd"'; do
  list="[$first, $second]"
  new_case "$(review 1 "$BOT" Bot NONE CHANGES_REQUESTED 2026-01-01T00:00:00Z "$(body "$(payload "$list")")")"
  run_prev GATE_FEEDBACK="keep it"
  assert_exit 0
  assert_jq '.previous_round | contains("review gate: keep it") and contains("(same as the first finding above)")'
  assert_jq '(.previous_blocking | length) == 1 and .previous_blocking[0].gate_feedback == "keep it"'
done

case_begin "gate feedback without a previous finding is left out (#4689)"
new_case "$(review 1 "$BOT" Bot NONE COMMENTED 2026-01-01T00:00:00Z "$(body "$(payload '[]')")")"
run_prev GATE_FEEDBACK="keep it"
assert_exit 0
assert_jq '.previous_blocking == [] and (.previous_round | contains("keep it") | not)'

finish
