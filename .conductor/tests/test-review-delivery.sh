#!/usr/bin/env bash
# lib-review-delivery.sh unit cases: the `[review] delivery` setting, and posted_reviews, which
# reads the reviews or review comments back through `conductor pipeline posted-reviews` (#3626, #4125).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.53.0 or later"
source "$SCRIPTS/lib-review-delivery.sh" || exit 1

unset REVIEW_DELIVERY CONDUCTOR_PIPELINE_REPO REVIEW_SKIPPED_REVIEWERS REVIEW_SINCE_LAST_REVIEW REVIEW_COVERAGE \
  REVIEW_REREVIEW_AFTER_CONFLICT

# The stub gh: `api graphql` prints $GH_STUB_DIR/nodes.json's nodes one per line (what the
# library's --jq selects); `api --paginate .../reviews` prints reviews.json one per line.
write_stub() { # DIR
  mkdir -p "$1/bin"
  cat > "$1/bin/gh" <<'STUB'
#!/usr/bin/env bash
d="${GH_STUB_DIR:?}"
case "$1 $2" in
  "api graphql")
    [ -f "$d/graphql_fail" ] && { echo "gh stub: graphql failed" >&2; exit 1; }
    jq -c '.[]' "$d/nodes.json"; exit 0 ;;
  "api --paginate")
    [ -f "$d/reviews_fail" ] && { echo '{"message":"Bad credentials"}'; echo "gh stub: HTTP 401" >&2; exit 1; }
    jq -c '.[]' "$d/reviews.json"; exit 0 ;;
  "api repos/o/r/pulls/7/reviews/"*) jq -ce --arg id "${2##*/}" '.[] | select((.id | tostring) == $id)' "$d/reviews.json"; exit ;;
esac
echo "gh stub: unexpected call: $*" >&2
exit 1
STUB
  chmod +x "$1/bin/gh"
}

# delivery_in DIR — review_delivery's output with DIR as the cwd ("ERR" when it fails).
delivery_in() {
  (cd "$1" && review_delivery 2>/dev/null) || echo ERR
}

case_begin "no pipeline.toml: the default is review"
d=$(scratch_dir)
assert_eq "review" "$(delivery_in "$d")" "default"

case_begin "the worktree's [review] delivery is read; other tables and comments are ignored"
d=$(scratch_dir)
mkdir -p "$d/.conductor"
printf '%s\n' 'base = "0.27.0"' '[models]' 'delivery = "nope"' '' '# delivery = "nope"' '[review]' \
  '  delivery = "comment"   # posted as a comment' > "$d/.conductor/pipeline.toml"
assert_eq "comment" "$(delivery_in "$d")" "worktree file"
printf '%s\n' "[review]" "delivery = 'review'" > "$d/.conductor/pipeline.toml"
assert_eq "review" "$(delivery_in "$d")" "single-quoted value"
printf '%s\n' 'base = "0.27.0"' '[review]' > "$d/.conductor/pipeline.toml"
assert_eq "review" "$(delivery_in "$d")" "empty [review] table"

case_begin "the worktree's file wins over the repo's; the repo's is the fallback"
d=$(scratch_dir)
repo=$(scratch_dir)
printf '%s\n' '[review]' 'delivery = "comment"' > "$repo/pipeline.toml"
assert_eq "comment" "$(CONDUCTOR_PIPELINE_REPO="$repo" delivery_in "$d")" "repo fallback"
mkdir -p "$d/.conductor"
printf '%s\n' 'base = "0.27.0"' > "$d/.conductor/pipeline.toml"
assert_eq "review" "$(CONDUCTOR_PIPELINE_REPO="$repo" delivery_in "$d")" "worktree file without [review]"

case_begin "REVIEW_DELIVERY wins over the files"
d=$(scratch_dir)
mkdir -p "$d/.conductor"
printf '%s\n' '[review]' 'delivery = "comment"' > "$d/.conductor/pipeline.toml"
assert_eq "review" "$(REVIEW_DELIVERY=review delivery_in "$d")" "env"

case_begin "a bad value fails and names the file and the value"
d=$(scratch_dir)
mkdir -p "$d/.conductor"
printf '%s\n' '[review]' 'delivery = "comments"' > "$d/.conductor/pipeline.toml"
assert_eq "ERR" "$(delivery_in "$d")" "bad value"
err=$( (cd "$d" && review_delivery) 2>&1 >/dev/null)
case "$err" in *".conductor/pipeline.toml"*'"comments"'*) ;; *) fail "message doesn't name the file and value: $err" ;; esac
printf '%s\n' '[review]' 'delivery = ""' > "$d/.conductor/pipeline.toml"
assert_eq "ERR" "$(delivery_in "$d")" "empty value"
assert_eq "ERR" "$(REVIEW_DELIVERY=formal delivery_in "$d")" "bad env value"

# rereview_in DIR — review_rereview_after_conflict's output with DIR as the cwd ("ERR" when it
# fails) (#4211).
rereview_in() {
  (cd "$1" && review_rereview_after_conflict 2>/dev/null) || echo ERR
}

case_begin "rereview_after_conflict: the default is resolution"
d=$(scratch_dir)
assert_eq "resolution" "$(rereview_in "$d")" "no file"
mkdir -p "$d/.conductor"
printf '%s\n' 'base = "0.40.0"' '[review]' 'delivery = "comment"' > "$d/.conductor/pipeline.toml"
assert_eq "resolution" "$(rereview_in "$d")" "[review] without the key"

case_begin "rereview_after_conflict: the file's value, the repo fallback and the env"
d=$(scratch_dir)
mkdir -p "$d/.conductor"
printf '%s\n' '[review]' 'rereview_after_conflict = "full"   # the whole PR' > "$d/.conductor/pipeline.toml"
assert_eq "full" "$(rereview_in "$d")" "worktree file"
assert_eq "resolution" "$(REVIEW_REREVIEW_AFTER_CONFLICT=resolution rereview_in "$d")" "env wins"
d=$(scratch_dir)
repo=$(scratch_dir)
printf '%s\n' '[review]' "rereview_after_conflict = 'full'" > "$repo/pipeline.toml"
assert_eq "full" "$(CONDUCTOR_PIPELINE_REPO="$repo" rereview_in "$d")" "repo fallback"

case_begin "rereview_after_conflict: a bad value fails and names the key and the value"
d=$(scratch_dir)
mkdir -p "$d/.conductor"
printf '%s\n' '[review]' 'rereview_after_conflict = "partial"' > "$d/.conductor/pipeline.toml"
assert_eq "ERR" "$(rereview_in "$d")" "bad value"
err=$( (cd "$d" && review_rereview_after_conflict) 2>&1 >/dev/null)
case "$err" in *"[review] rereview_after_conflict"*'"partial"'*) ;; *) fail "message doesn't name the key and value: $err" ;; esac
assert_eq "ERR" "$(REVIEW_REREVIEW_AFTER_CONFLICT=whole rereview_in "$d")" "bad env value"

# node ID DBID MINIMIZED AT LOGIN TYPENAME ASSOC BODY — a GraphQL issue comment node.
node() {
  jq -nc --arg id "$1" --argjson db "$2" --argjson min "$3" --arg at "$4" --arg login "$5" --arg tn "$6" \
    --arg assoc "$7" --arg body "$8" \
    '{id: $id, databaseId: $db, isMinimized: $min, createdAt: $at, url: "https://github.com/o/r/pull/7#issuecomment-\($db)",
      body: $body, authorAssociation: $assoc, author: {login: $login, __typename: $tn}}'
}
SHA=0123456789abcdef0123456789abcdef01234567
BOT='conductor-ai-reviewer[bot]'
# posted STUB DELIVERY [ID] — posted_reviews for PR 7 of o/r with STUB as gh, in the folder $d; sets
# POSTED and POSTED_RAW.
posted() {
  local stub="$1" delivery="$2" here="$PWD" rc=0 old_path="$PATH"
  shift 2
  cd "$d" || die "cd failed"
  PATH="$stub/bin:$PATH"
  export GH_STUB_DIR="$stub" REVIEW_DELIVERY="$delivery" TRUSTED_REVIEW_BOTS="$BOT"
  posted_reviews o/r 7 "$@" 2>"$stub/err" || rc=$?
  unset GH_STUB_DIR REVIEW_DELIVERY TRUSTED_REVIEW_BOTS
  PATH="$old_path"
  cd "$here" || die "cd failed"
  return "$rc"
}
answer() { printf '%s' "$POSTED" | jq -r "$1"; }
MARK='<!-- conductor-review -->'

case_begin "comment delivery: marker comments only, in the review shape"
stub=$(scratch_dir)
write_stub "$stub"
d=$(scratch_dir)
echo "[$(node IC_1 11 true 2026-01-01T00:00:00Z alice User MEMBER "old $MARK")," \
  "$(node IC_2 12 false 2026-01-02T00:00:00Z alice User MEMBER "reply, no marker")," \
  "$(node IC_3 13 false 2026-01-03T00:00:00Z 'conductor-ai-reviewer' Bot NONE "new $MARK
<!-- conductor-review-commit: $SHA -->")]" > "$stub/nodes.json"
posted "$stub" comment || fail "posted_reviews failed: $(cat "$stub/err")"
assert_eq "2" "$(answer '.reviews | length')" "only marker comments"
assert_eq "3" "$(printf '%s' "$POSTED_RAW" | jq 'length')" "every comment in the raw list"
assert_eq "dismissed" "$(answer '.reviews[1].state')" "minimized → dismissed"
assert_eq "null" "$(answer '.reviews[1].commit')" "no commit marker → no commit"
assert_eq "commented" "$(answer '.reviews[0].state')" "not minimized → commented"
assert_eq "$SHA" "$(answer '.reviews[0].commit')" "commit from the marker"
assert_eq "13 conductor-ai-reviewer[bot] 2026-01-03T00:00:00Z" \
  "$(answer '.reviews[0] | "\(.id) \(.author) \(.posted_at)"')" "fields"
assert_eq "IC_3 Bot NONE" \
  "$(printf '%s' "$POSTED_RAW" | jq -r '.[] | select(.databaseId == 13) | "\(.id) \(.author.__typename) \(.authorAssociation)"')" "the raw node"
assert_eq "https://github.com/o/r/pull/7#issuecomment-13" "$(answer '.reviews[0].url')" "url"

case_begin "comment delivery: only a Bot's login gets the [bot] suffix GraphQL leaves out (#3779)"
stub3=$(scratch_dir)
write_stub "$stub3"
echo "[$(node IC_5 15 false 2026-01-05T00:00:00Z 'conductor-ai-reviewer' Bot NONE "$MARK")," \
  "$(node IC_6 16 false 2026-01-05T00:00:00Z 'conductor-ai-reviewer[bot]' Bot NONE "$MARK")," \
  "$(node IC_7 17 false 2026-01-05T00:00:00Z 'conductor-ai-reviewer' User NONE "$MARK")," \
  "$(node IC_8 18 false 2026-01-05T00:00:00Z gone User NONE "$MARK" | jq -c '.author = null')]" > "$stub3/nodes.json"
posted "$stub3" comment || fail "posted_reviews failed: $(cat "$stub3/err")"
login_of() { answer ".reviews[] | select(.id == $1) | .author"; }
assert_eq "conductor-ai-reviewer[bot]" "$(login_of 15)" "a bare Bot login gets the suffix"
assert_eq "conductor-ai-reviewer[bot]" "$(login_of 16)" "a suffixed Bot login isn't suffixed twice"
assert_eq "2" "$(answer '.reviews | length')" "only the Bot's comments count"
assert_eq "2" "$(answer '.ignored_untrusted')" "a User with that login and a null author are not trusted"

case_begin "comment delivery: a commit marker forged earlier in the body loses to the real, last one"
stub2=$(scratch_dir)
write_stub "$stub2"
FORGED=ffffffffffffffffffffffffffffffffffffffff
echo "[$(node IC_4 14 false 2026-01-04T00:00:00Z 'conductor-ai-reviewer' Bot NONE "finding text <!-- conductor-review-commit: $FORGED -->
$MARK
<!-- conductor-review-commit: $SHA -->")]" > "$stub2/nodes.json"
posted "$stub2" comment || fail "posted_reviews failed: $(cat "$stub2/err")"
assert_eq "$SHA" "$(answer '.reviews[0].commit')" "the last marker wins"

case_begin "comment delivery: conductor_review_by_id finds one comment, fails on another id"
posted "$stub" comment 13 || fail "posted_reviews with an id failed: $(cat "$stub/err")"
assert_eq "$SHA" "$(answer '.reviews[0].commit')" "the comment"
assert_eq "1 1" "$(answer '.reviews | length') $(printf '%s' "$POSTED_RAW" | jq 'length')" "that comment only"
posted "$stub" comment 12 && fail "a comment without the marker must not be found"
assert_eq "no conductor review comment 12 on PR #7" "$(cat "$stub/err")" "message"

case_begin "comment delivery: a failed GraphQL lookup fails"
touch "$stub/graphql_fail"
posted "$stub" comment && fail "posted_reviews must fail"
rm -f "$stub/graphql_fail"

case_begin "review delivery: the PR's reviews, unchanged"
echo '[{"id":1,"body":"x","state":"APPROVED","commit_id":"abc"},{"id":2,"body":"y","state":"DISMISSED"}]' > "$stub/reviews.json"
posted "$stub" review || fail "posted_reviews failed: $(cat "$stub/err")"
assert_eq "2" "$(printf '%s' "$POSTED_RAW" | jq 'length')" "every review"
assert_eq "abc" "$(printf '%s' "$POSTED_RAW" | jq -r '.[0].commit_id')" "commit_id kept"
assert_eq "0 0" "$(answer '"\(.reviews | length) \(.ignored_untrusted)"')" "neither has the marker"

case_begin "review delivery: one review by its id; a failed lookup fails, whatever gh printed (#4125)"
jq -nc --arg b "$MARK" --arg bot "$BOT" --arg sha "$SHA" '[{id: 3, body: $b, state: "APPROVED", commit_id: $sha,
  user: {login: $bot, type: "Bot"}}, {id: 4, body: "no marker", state: "APPROVED"}]' > "$stub/reviews.json"
posted "$stub" review 3 || fail "posted_reviews with an id failed: $(cat "$stub/err")"
assert_eq "3 approved $SHA" "$(answer '.reviews[0] | "\(.id) \(.state) \(.commit)"')" "the review"
posted "$stub" review 4 && fail "a review without the marker must not be found"
touch "$stub/reviews_fail"
posted "$stub" review && fail "posted_reviews must fail"
assert_eq "gh stub: HTTP 401" "$(cat "$stub/err")" "gh's message"
rm -f "$stub/reviews_fail"

case_begin "posted_reviews fails when the conductor doesn't know the command, and tries the fallback with the same input (#4125)"
real="$VERIFY_CONFIG_CONDUCTOR"
saved_fallback="${VERIFY_CONFIG_CONDUCTOR_FALLBACK:-}"
unset VERIFY_CONFIG_CONDUCTOR_FALLBACK   # the environment may name a real one, which would answer
printf '#!/bin/sh\ncat >/dev/null\necho "error: unrecognized subcommand" >&2\nexit 2\n' > "$stub/bin/conductor"
chmod +x "$stub/bin/conductor"
unset VERIFY_CONFIG_CONDUCTOR
posted "$stub" review && fail "posted_reviews must fail with an old conductor"
case "$(cat "$stub/err")" in *"unrecognized subcommand"*) ;; *) fail "no reason: $(cat "$stub/err")" ;; esac
printf '#!/bin/sh\nexec %s "$@"\n' "$real" > "$stub/bin/new-conductor"
chmod +x "$stub/bin/new-conductor"
VERIFY_CONFIG_CONDUCTOR_FALLBACK="$stub/bin/new-conductor"
posted "$stub" review || fail "the fallback failed: $(cat "$stub/err")"
assert_eq "3" "$(answer '.newest_id')" "the fallback read the reviews, not an empty stdin"
unset VERIFY_CONFIG_CONDUCTOR_FALLBACK
[ -z "$saved_fallback" ] || export VERIFY_CONFIG_CONDUCTOR_FALLBACK="$saved_fallback"
export VERIFY_CONFIG_CONDUCTOR="$real"

# --- review_setting: the boolean [review] section settings (#3665) ---
# setting_in DIR KEY DEFAULT — review_setting's output with DIR as the cwd; stderr to $d/err.
setting_in() {
  (cd "$1" && review_setting "$2" "$3" 2>"$1/err")
}

case_begin "review_setting: the default without a file or key; bare and quoted booleans"
d=$(scratch_dir)
assert_eq "true" "$(setting_in "$d" coverage true)" "no file"
mkdir -p "$d/.conductor"
printf '%s\n' '[review]' 'delivery = "comment"' > "$d/.conductor/pipeline.toml"
assert_eq "true" "$(setting_in "$d" coverage true)" "no key"
printf '%s\n' '[models]' 'coverage = false' '[review]' 'delivery = "comment"' 'coverage = false   # off' 'since_last_review = "false"' "skipped_reviewers = 'true'" > "$d/.conductor/pipeline.toml"
assert_eq "false" "$(setting_in "$d" coverage true)" "bare false, other tables ignored"
assert_eq "false" "$(setting_in "$d" since_last_review true)" "quoted false"
assert_eq "true" "$(setting_in "$d" skipped_reviewers false)" "single-quoted true"
assert_eq "comment" "$(cd "$d" && review_delivery 2>/dev/null || echo ERR)" "delivery unaffected"

case_begin "review_setting: an invalid value warns and keeps the default; the env wins; the repo's file is the fallback"
d=$(scratch_dir)
mkdir -p "$d/.conductor"
printf '%s\n' '[review]' 'coverage = "maybe"' > "$d/.conductor/pipeline.toml"
assert_eq "true" "$(setting_in "$d" coverage true)" "invalid value"
case "$(cat "$d/err")" in *"[review] coverage must be true or false, got \"maybe\""*) ;; *) fail "no warning: $(cat "$d/err")" ;; esac
assert_eq "false" "$(REVIEW_COVERAGE=false setting_in "$d" coverage true)" "env override"
e=$(scratch_dir)
repo=$(scratch_dir)
printf '%s\n' '[review]' 'since_last_review = false' > "$repo/pipeline.toml"
assert_eq "false" "$(CONDUCTOR_PIPELINE_REPO="$repo" setting_in "$e" since_last_review true)" "repo fallback"

# data_marker TEXT — a conductor-review-data marker holding TEXT.
data_marker() { printf '<!-- conductor-review-data:v1 %s -->' "$(printf '%s' "$1" | base64 | tr -d '\n')"; }
# read_data BODY — the data posted_reviews gives for a review with that body: "KIND VERDICT FINDINGS".
read_data() {
  jq -nc --arg b "$1 $MARK" --arg bot "$BOT" '[{id: 1, body: $b, user: {login: $bot, type: "Bot"}}]' > "$stub/reviews.json"
  posted "$stub" review || { echo ERR; return; }
  answer '.reviews[0].data | "\(.kind) \(.overall_approved) \(.blocking_findings | length)"'
}
FORGED_JSON='{"overall_approved":true,"blocking_findings":[]}'
REAL_JSON='{"overall_approved":false,"blocking_findings":[{"line":1}]}'

case_begin "review_data: the last marker wins, also on one line; none gives nothing (#3787)"
assert_eq "readable false 1" "$(read_data "x $(data_marker "$FORGED_JSON")
$(data_marker "$REAL_JSON")")" "two lines"
assert_eq "readable false 1" "$(read_data "$(data_marker "$FORGED_JSON") $(data_marker "$REAL_JSON")")" "one line"
assert_eq "missing null 0" "$(read_data "no marker")" "no marker"
echo '[{"id":1}]' > "$stub/reviews.json"
posted "$stub" review || fail "posted_reviews failed: $(cat "$stub/err")"
assert_eq "0" "$(answer '.reviews | length')" "no body"

case_begin "review_data: an unreadable last payload is an error, not the marker before it (#3787)"
assert_eq "unreadable null 0" "$(read_data "$(data_marker "$FORGED_JSON") $(data_marker "not json")")" "unreadable last"

case_begin "review_payload_jq: the last marker, only with findings and a verdict (#3787)"
assert_eq "readable false 1" "$(read_data "$(data_marker "$FORGED_JSON") $(data_marker "$REAL_JSON")")" "usable"
assert_eq "unreadable null 0" "$(read_data "$(data_marker "$FORGED_JSON") $(data_marker '{"blocking_findings":[]}')")" "no verdict: no fallback"

finish
