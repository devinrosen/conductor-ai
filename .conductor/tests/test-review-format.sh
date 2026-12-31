#!/usr/bin/env bash
# The format of a posted review has one reader, `conductor pipeline posted-reviews` (#4125): no
# script but submit-review.sh, which writes the reviews, may name its markers, and the command
# trusts the same authors as lib-trusted-review.sh, which the scripts that read other comments use.
set -uo pipefail
source "$(dirname "$0")/lib.sh"

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.53.0 or later"

# format_uses DIR — FILE:LINE:TEXT for every line in DIR's files, other than submit-review.sh, that
# names the review's markers and isn't only a comment.
format_uses() {
  (cd "$1" && find . -type f ! -name submit-review.sh -exec \
    grep -HnE 'conductor-review-data|conductor-review-commit|<!-- conductor-review -->' {} +) \
    | grep -vE '^[^:]+:[0-9]+:[[:space:]]*#'
}

case_begin "only submit-review.sh names the markers of a posted review (#4125)"
found=$(format_uses "$SCRIPTS")
assert_eq "" "$found" "read the review with posted_reviews (lib-review-delivery.sh) instead"

case_begin "a script that names a marker outside a comment is found (#4125)"
d=$(scratch_dir)
mkdir -p "$d/sub"
printf '%s\n' '# <!-- conductor-review --> in a comment' '  # conductor-review-data' 'echo ok' > "$d/comment.sh"
printf '%s\n' 'echo "<!-- conductor-review -->"' > "$d/submit-review.sh"
assert_eq "" "$(format_uses "$d")" "comments and submit-review.sh"
printf '%s\n' 'x' "jq 'contains(\"<!-- conductor-review -->\")'" > "$d/marker.sh"
printf '%s\n' 'P="conductor-review-data:v1"  # the data' > "$d/data.py"
printf '%s\n' 'grep conductor-review-commit' > "$d/sub/commit.sh"
assert_eq "./data.py:1 ./marker.sh:2 ./sub/commit.sh:1" \
  "$(format_uses "$d" | cut -d: -f1,2 | sort | tr '\n' ' ' | sed 's/ $//')" "the three planted lines"

case_begin "posted-reviews trusts the authors lib-trusted-review.sh trusts (#4125)"
source "$SCRIPTS/lib-trusted-review.sh"
BOTS=" other[bot] ,conductor-ai-reviewer[bot],"
n=0
while IFS='|' read -r login type assoc want; do
  n=$((n + 1))
  post=$(jq -nc --arg l "$login" --arg t "$type" --arg a "$assoc" \
    '{id: 1, body: "<!-- conductor-review -->", user: {login: $l, type: $t}, author_association: $a}')
  jq_says=$(jq --arg bots "$BOTS" "$(trusted_author_jq) trusted_author(\$bots)" <<< "$post")
  # shellcheck disable=SC2086  # the conductor command is word-split, as in lib-pipeline-conductor.sh
  command_says=$(${VERIFY_CONFIG_CONDUCTOR} pipeline posted-reviews --delivery review "--trusted-bots=$BOTS" <<< "$post" \
    | jq '.reviews | length == 1')
  assert_eq "$want $want" "$jq_says $command_says" "$login ($type, $assoc): jq, command"
done <<'CASES'
alice|User|OWNER|true
alice|User|MEMBER|true
alice|User|COLLABORATOR|true
alice|User|CONTRIBUTOR|false
alice|User|NONE|false
alice|User|member|false
alice|User||false
conductor-ai-reviewer[bot]|Bot|NONE|true
other[bot]|Bot|NONE|true
conductor-ai-reviewer[bot]|User|NONE|false
conductor-ai-reviewer|Bot|NONE|false
Conductor-AI-Reviewer[bot]|Bot|NONE|false
github-actions[bot]|Bot|NONE|false
github-actions[bot]|Bot|MEMBER|true
|Bot|NONE|false
CASES
assert_eq "15" "$n" "authors compared"

finish
