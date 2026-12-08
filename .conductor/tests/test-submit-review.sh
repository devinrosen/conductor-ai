#!/usr/bin/env bash
# submit-review.sh end to end against a stub gh: the posted-review lookup (#3331).
set -uo pipefail
source "$(dirname "$0")/lib.sh"

# The stub gh, driven by files in $GH_STUB_DIR:
#   user          login `gh api user` prints; without the file it fails like an App token (403)
#   author        the PR author's login
#   poster        JSON user of reviews posted by `gh pr review` (default: the conductor bot)
#   reviews.json  the PR's reviews, one JSON array per page; `gh pr review` appends to the last page
#   drop_post     when present, `gh pr review` posts nothing
#   releases      tag names `gh api .../releases` prints; releases_fail makes it fail
#   posted        written: the review flag of each `gh pr review`
#   nodes.json    comment delivery: the PR's GraphQL issue comment nodes (default [])
#   comment_body  written: the body of `gh pr comment`, which prints an #issuecomment-7001 URL
#   order         written: "comment" per `gh pr comment`, "minimize ID" per minimizeComment
# Any call it doesn't know fails loudly, so a test can't reach the network.
write_stub() { # DIR
  mkdir -p "$1/bin"
  cat > "$1/bin/gh" <<'STUB'
#!/usr/bin/env bash
d="${GH_STUB_DIR:?}"
case "$1 $2" in
  "repo view") echo "o/r"; exit 0 ;;
  "api user")
    if [ -f "$d/user" ]; then cat "$d/user"; exit 0; fi
    echo "gh: Resource not accessible by integration (HTTP 403)" >&2; exit 1 ;;
  "pr view") cat "$d/author"; exit 0 ;;
  "api --paginate")
    [ -f "$d/reviews.json" ] || echo '[]' > "$d/reviews.json"
    if [ "${4:-}" = "--jq" ]; then jq -r "$5" "$d/reviews.json"; else cat "$d/reviews.json"; fi
    exit 0 ;;
  "api repos/devinrosen/conductor-ai/releases")
    [ -f "$d/releases_fail" ] && { echo "gh: HTTP 404" >&2; exit 1; }
    cat "$d/releases"; exit 0 ;;
  "api --method") exit 0 ;;
  "api graphql")
    case "$*" in
      *minimizeComment*)
        for a in "$@"; do case "$a" in id=*) echo "minimize ${a#id=}" >> "$d/order" ;; esac; done
        exit 0 ;;
    esac
    [ -f "$d/nodes.json" ] || echo '[]' > "$d/nodes.json"
    jq -c '.[]' "$d/nodes.json"; exit 0 ;;
  "pr comment")
    while [ $# -gt 0 ]; do [ "$1" = "--body-file" ] && cp "$2" "$d/comment_body"; shift; done
    echo comment >> "$d/order"
    echo "https://github.com/o/r/pull/7#issuecomment-7001"; exit 0 ;;
  "label create") echo "$3" >> "$d/labels_created"; exit 0 ;;
  "issue list") echo '[]'; exit 0 ;;
  "issue create")
    while [ $# -gt 0 ]; do [ "$1" = "--label" ] && echo "$2" >> "$d/labels_applied"; shift; done
    echo "https://github.com/o/r/issues/900"; exit 0 ;;
  "issue view") exit 0 ;;
  "issue edit") exit 0 ;;
  "pr review")
    flag="$4"
    while [ $# -gt 0 ]; do [ "$1" = "--body-file" ] && body_file="$2"; shift; done
    echo "$flag" >> "$d/posted"
    [ -f "$d/drop_post" ] && exit 0
    n=$(cat "$d/counter" 2>/dev/null || echo 5000)
    echo $((n + 1)) > "$d/counter"
    poster='{"login":"conductor-ai-reviewer[bot]","type":"Bot"}'
    [ -f "$d/poster" ] && poster=$(cat "$d/poster")
    [ -f "$d/reviews.json" ] || echo '[]' > "$d/reviews.json"
    jq -c -s --argjson id "$n" --argjson user "$poster" --rawfile body "$body_file" \
      '{id: $id, user: $user, body: $body, submitted_at: (now | floor | todate),
        html_url: "https://github.com/o/r/pull/7#pullrequestreview-\($id)"} as $r
       | (if length == 0 then [[$r]] else (.[-1] += [$r]) end) | .[]' \
      "$d/reviews.json" > "$d/reviews.new" && mv "$d/reviews.new" "$d/reviews.json"
    exit 0 ;;
esac
echo "gh stub: unexpected call: $*" >&2
exit 1
STUB
  chmod +x "$1/bin/gh"
  # conductor pipeline fetch V --json: the fixture tree $CONDUCTOR_STUB_DIR/V, or a failure.
  cat > "$1/bin/conductor" <<'STUB'
#!/usr/bin/env bash
if [ "$1 $2" = "pipeline fetch" ] && [ "${4:-}" = "--json" ]; then
  [ -d "${CONDUCTOR_STUB_DIR:?}/$3" ] || { echo "no such base $3" >&2; exit 1; }
  printf '{"version":"%s","path":"%s/%s"}\n' "$3" "$CONDUCTOR_STUB_DIR" "$3"
  exit 0
fi
echo "conductor stub: unexpected call: $*" >&2
exit 1
STUB
  chmod +x "$1/bin/conductor"
}

PRIOR='{"overall_approved":false,"reviewed_by":"Correctness","summary":"s",
  "blocking_findings":[{"file":"src/a.txt","line":1,"severity":"critical","reviewer":"Correctness","message":"m"}],
  "off_diff_findings":[]}'

# new_case — scratch repo with a non-pipeline change, a stub dir in $stub, and cd into the repo.
new_case() {
  repo=$(scratch_repo)
  cd "$repo" || die "cd failed"
  commit_file "$repo" README.md base init
  git update-ref refs/remotes/origin/main HEAD
  git checkout -q -b feature
  commit_file "$repo" src/a.txt change "change"
  stub=$(scratch_dir)
  write_stub "$stub"
  echo bob > "$stub/author"
}

run_submit() { # [ENV=VAL...]
  run_script submit-review.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" GH_RETRY_DELAYS=0 \
    PR_NUMBER=7 BASE_BRANCH=main FILE_OFF_DIFF=false PRIOR_OUTPUT="$PRIOR" "$@"
}

# review ID LOGIN TYPE SUBMITTED_AT [BODY] — a review object.
review() {
  jq -nc --argjson id "$1" --arg login "$2" --arg type "$3" --arg at "$4" \
    --arg body "${5:-<!-- conductor-review -->}" \
    '{id: $id, user: {login: $login, type: $type}, body: $body, submitted_at: $at,
      html_url: "https://github.com/o/r/pull/7#pullrequestreview-\($id)"}'
}
OLD="2020-01-01T00:00:00Z"

case_begin "bot poster, gh api user fails: the posted review is recorded"
new_case
echo "[$(review 100 'conductor-ai-reviewer[bot]' Bot "$OLD")]" > "$stub/reviews.json"
run_submit
assert_exit 0
assert_jq '.review_id == 5000'
assert_jq '.review_url | endswith("pullrequestreview-5000")'
assert_jq '.event == "REQUEST_CHANGES"'

case_begin "review delivery: the body carries the reviewed commit marker (#3626)"
posted_body=$(jq -r '.[-1].body' "$stub/reviews.json" 2>/dev/null || jq -r '.[-1][-1].body' "$stub/reviews.json")
case "$posted_body" in
  *"<!-- conductor-review-commit: $(git rev-parse HEAD) -->"*) ;;
  *) fail "no commit marker in the review body: $posted_body" ;;
esac
[ -f "$stub/comment_body" ] && fail "review delivery posted a PR comment"

case_begin "comment delivery: posts a marked PR comment, then folds the earlier trusted ones (#3626)"
new_case
cnode() { # NODE_ID DBID MINIMIZED LOGIN ASSOC
  jq -nc --arg id "$1" --argjson db "$2" --argjson min "$3" --arg login "$4" --arg assoc "$5" \
    '{id: $id, databaseId: $db, isMinimized: $min, createdAt: "2020-01-01T00:00:00Z",
      url: "https://github.com/o/r/pull/7#issuecomment-\($db)", body: "old <!-- conductor-review -->",
      authorAssociation: $assoc, author: {login: $login, __typename: "User"}}'
}
echo "[$(cnode IC_0 10 true alice MEMBER), $(cnode IC_1 11 false alice MEMBER), $(cnode IC_9 19 false mallory NONE)]" > "$stub/nodes.json"
echo alice > "$stub/user"
echo alice > "$stub/author"
run_script submit-review.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" GH_RETRY_DELAYS=0 \
  PR_NUMBER=7 BASE_BRANCH=main FILE_OFF_DIFF=false PRIOR_OUTPUT="$PRIOR" REVIEW_DELIVERY=comment
assert_exit 0
assert_jq '.event == "COMMENT"'
assert_jq '.review_id == 7001'
assert_jq '.review_url | endswith("#issuecomment-7001")'
[ -f "$stub/posted" ] && fail "comment delivery submitted a formal review: $(cat "$stub/posted")"
assert_eq "comment
minimize IC_1" "$(cat "$stub/order" 2>/dev/null)" "post first, then fold only the earlier trusted, unfolded comment"
case "$(cat "$stub/comment_body" 2>/dev/null)" in
  *"Changes Requested"*"<!-- conductor-review -->"*"<!-- conductor-review-commit: $(git rev-parse HEAD) -->"*"conductor-review-data:v1"*) ;;
  *) fail "comment body lacks the heading or markers: $(cat "$stub/comment_body" 2>/dev/null)" ;;
esac

case_begin "plain-user poster: the posted review is recorded"
new_case
echo alice > "$stub/user"
echo '{"login":"alice","type":"User"}' > "$stub/poster"
run_submit
assert_exit 0
assert_jq '.review_id == 5000'
assert_jq '.event == "REQUEST_CHANGES"'

case_begin "own PR: COMMENT event, review still recorded"
new_case
echo alice > "$stub/user"
echo alice > "$stub/author"
echo '{"login":"alice","type":"User"}' > "$stub/poster"
run_submit
assert_exit 0
assert_jq '.review_id == 5000'
assert_jq '.event == "COMMENT"'

case_begin "only an older conductor review: nothing recorded, the context says so"
new_case
touch "$stub/drop_post"
echo "[$(review 100 'conductor-ai-reviewer[bot]' Bot "$OLD")]" > "$stub/reviews.json"
run_submit
assert_exit 0
assert_jq '.review_id == null'
assert_jq '.review_url == null'
assert_context_contains "could not be looked up"
assert_stderr_contains "could not look up the URL"

case_begin "a bot review outranks a newer human marker review in the window"
new_case
future=$(jq -nr '(now + 60) | floor | todate')
echo "[$(review 999999 carol User "$future")]" > "$stub/reviews.json"
run_submit
assert_exit 0
assert_jq '.review_id == 5000'

case_begin "paginated reviews: the review on the last page is found"
new_case
{
  echo "[$(review 100 'conductor-ai-reviewer[bot]' Bot "$OLD")]"
  echo "[$(review 101 carol User "$OLD" 'no marker')]"
} > "$stub/reviews.json"
run_submit
assert_exit 0
assert_jq '.review_id == 5000'
assert_jq '.review_url | endswith("pullrequestreview-5000")'

case_begin "decided findings are listed as not blocking and carried in the review data (#3484)"
new_case
OLD_PRIOR="$PRIOR"
PRIOR='{"overall_approved":true,"reviewed_by":"Architecture","summary":"s",
  "blocking_findings":[],"off_diff_findings":[],
  "decided_findings":[{"file":"src/a.txt","line":1,"severity":"warning","reviewer":"Architecture","decision":1,"message":"should not be a breaking change"}]}'
run_submit
PRIOR="$OLD_PRIOR"
assert_exit 0
posted_body=$(jq -r '.[-1].body' "$stub/reviews.json" 2>/dev/null || jq -r '.[-1][-1].body' "$stub/reviews.json")
case "$posted_body" in
  *"### Disputes a decision made at the plan gate (1, not blocking)"*"(Architecture, decision 1) — should not be a breaking change"*) ;;
  *) fail "decided finding not listed in the review body: $posted_body" ;;
esac
payload=$(printf '%s' "$posted_body" | sed -n 's/.*conductor-review-data:v1 \([A-Za-z0-9+\/=]*\) -->.*/\1/p' | base64 -d 2>/dev/null)
assert_eq "1" "$(printf '%s' "$payload" | jq '.decided_findings | length' 2>/dev/null)" "decided_findings in the payload"
assert_eq "true" "$(printf '%s' "$payload" | jq '.overall_approved' 2>/dev/null)" "approved in the payload"

case_begin "an answered Security finding goes back to blocking unless a person answered it (#3624)"
new_case
OLD_PRIOR="$PRIOR"
PRIOR='{"overall_approved":true,"reviewed_by":"Security","summary":"s","blocking_findings":[],"off_diff_findings":[],
  "answered_findings":[{"file":"src/a.txt","line":1,"severity":"warning","reviewer":"Security","message":"m","answered_by":"bot","reply":"r","answered_by_person":false}]}'
run_submit
assert_exit 0
assert_jq '.event == "REQUEST_CHANGES"'
new_case
PRIOR='{"overall_approved":true,"reviewed_by":"Security","summary":"s","blocking_findings":[],"off_diff_findings":[],
  "answered_findings":[{"file":"src/a.txt","line":1,"severity":"warning","reviewer":"Security","message":"m","answered_by":"owner","reply":"r","answered_by_person":true}]}'
run_submit
PRIOR="$OLD_PRIOR"
assert_exit 0
assert_jq '.event != "REQUEST_CHANGES"'

case_begin "warnings go to stderr, not next to the FLOW_OUTPUT on stdout (#3537)"
new_case
# origin/same points at HEAD, so the diff against it is empty.
git update-ref refs/remotes/origin/same HEAD
run_script submit-review.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" GH_RETRY_DELAYS=0 \
  PR_NUMBER=7 BASE_BRANCH=same FILE_OFF_DIFF=false PRIOR_OUTPUT="$PRIOR"
assert_exit 0
assert_stderr_contains "skipping off-diff filter"
assert_stdout_not_contains "Warning:"
require_flow_output

case_begin "a change to lib-review-pipeline.sh withholds the approval like any review-pipeline file (#3610)"
new_case
commit_file "$repo" .conductor/scripts/lib-review-pipeline.sh change "pipeline lib"
OLD_PRIOR="$PRIOR"
PRIOR='{"overall_approved":true,"reviewed_by":"Correctness","summary":"s","blocking_findings":[],"off_diff_findings":[]}'
run_submit
PRIOR="$OLD_PRIOR"
assert_exit 0
assert_eq "--comment" "$(tail -1 "$stub/posted")" "posted as a comment, not an approval"

# --- REVIEW_NOTICE / REVIEW_NOTICE_WITHHOLD from review-pr's pipeline-notice step (#3641) ---
GIVEN_NOTICE='> [!WARNING]
> **Given notice** from the pipeline-notice step.

- `given/file.md`'
last_body() { jq -r '.[-1].body' "$stub/reviews.json" 2>/dev/null || jq -r '.[-1][-1].body' "$stub/reviews.json"; }

case_begin "given notice and withhold=true: the body has it verbatim and a clean diff is a COMMENT (#3641)"
new_case
OLD_PRIOR="$PRIOR"
PRIOR='{"overall_approved":true,"reviewed_by":"Correctness","summary":"s","blocking_findings":[],"off_diff_findings":[]}'
run_submit REVIEW_NOTICE="$GIVEN_NOTICE" REVIEW_NOTICE_WITHHOLD=true
PRIOR="$OLD_PRIOR"
assert_exit 0
assert_eq "--comment" "$(tail -1 "$stub/posted")" "posted as a comment, not an approval"
case "$(last_body)" in *"$GIVEN_NOTICE"*) ;; *) fail "given notice not in the body: $(last_body)" ;; esac
case "$(last_body)" in *"changes the review pipeline that reviewed it"*) fail "recomputed the notice" ;; esac

case_begin "given empty notice and withhold=false win over a review-file change: approved, no notice (#3641)"
new_case
commit_file "$repo" .conductor/agents/review-correctness.md change "review agent"
OLD_PRIOR="$PRIOR"
PRIOR='{"overall_approved":true,"reviewed_by":"Correctness","summary":"s","blocking_findings":[],"off_diff_findings":[]}'
run_submit REVIEW_NOTICE= REVIEW_NOTICE_WITHHOLD=false
PRIOR="$OLD_PRIOR"
assert_exit 0
assert_eq "--approve" "$(tail -1 "$stub/posted")" "approved with the given flag"
case "$(last_body)" in *"[!WARNING]"*) fail "notice added despite the given values: $(last_body)" ;; esac

case_begin "placeholder withhold flag (an older review-pr.wf): submit-review computes the notice itself (#3641)"
new_case
commit_file "$repo" .conductor/agents/review-correctness.md change "review agent"
OLD_PRIOR="$PRIOR"
PRIOR='{"overall_approved":true,"reviewed_by":"Correctness","summary":"s","blocking_findings":[],"off_diff_findings":[]}'
run_submit REVIEW_NOTICE='{{pipeline_notice}}' REVIEW_NOTICE_WITHHOLD='{{pipeline_notice_withhold}}'
PRIOR="$OLD_PRIOR"
assert_exit 0
assert_eq "--comment" "$(tail -1 "$stub/posted")" "posted as a comment, not an approval"
case "$(last_body)" in *"changes the review pipeline that reviewed it"*) ;; *) fail "fallback notice missing: $(last_body)" ;; esac
case "$(last_body)" in *"{{pipeline_notice}}"*) fail "placeholder leaked into the body" ;; esac

case_begin "off-diff labels are allowlisted: an injected label is never created or applied (#3539)"
new_case
OLD_PRIOR="$PRIOR"
PRIOR='{"overall_approved":true,"reviewed_by":"Security","summary":"s","blocking_findings":[],
  "off_diff_findings":[{"file":"src/old.txt","line":3,"severity":"warning","title":"t","reviewer":"Security","message":"m",
    "labels":["bug","pwned","security"]}]}'
run_script submit-review.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" GH_RETRY_DELAYS=0 \
  PR_NUMBER=7 BASE_BRANCH=main FILE_OFF_DIFF=true PRIOR_OUTPUT="$PRIOR"
PRIOR="$OLD_PRIOR"
assert_exit 0
assert_stderr_contains "ignoring off-diff label pwned"
created=$(cat "$stub/labels_created" 2>/dev/null)
applied=$(cat "$stub/labels_applied" 2>/dev/null)
case "$created" in *pwned*) fail "pwned label was created: $created" ;; esac
case "$applied" in *pwned*) fail "pwned label was applied: $applied" ;; esac
for l in conductor-off-diff bug security; do
  printf '%s\n' "$applied" | grep -qx "$l" || fail "label $l not applied: $applied"
done

case_begin "every label aggregate-reviews can produce is in the submit-review allowlist (#3539)"
allow=$(sed -n 's/^OFF_DIFF_LABEL_ALLOWLIST="\(.*\)"$/\1/p' "$SCRIPTS/submit-review.sh")
[ -n "$allow" ] || fail "OFF_DIFF_LABEL_ALLOWLIST not found in submit-review.sh"
produced=$( { grep -o 'labels: \[[^]]*\]' "$SCRIPTS/aggregate-reviews.sh" | grep -o '"[a-z-]*"' | tr -d '"'; echo bug; } | sort -u)
[ -n "$produced" ] || fail "no labels found in aggregate-reviews.sh"
for l in $produced; do
  case " $allow " in *" $l "*) ;; *) fail "label $l from aggregate-reviews.sh is not in the allowlist [$allow]" ;; esac
done

# --- pin change section (#3596) ---
APPROVED='{"overall_approved":true,"reviewed_by":"Correctness","summary":"s","blocking_findings":[],"off_diff_findings":[]}'

# pin_case OLD NEW — a repo whose main pins OLD (empty: no pipeline.toml) and whose branch pins NEW
# (empty: file untouched), with fixture base trees under $trees and a releases list.
pin_case() {
  repo=$(scratch_repo)
  cd "$repo" || die "cd failed"
  commit_file "$repo" README.md base init
  [ -n "$1" ] && commit_file "$repo" .conductor/pipeline.toml "base = \"$1\"" "pin"
  git update-ref refs/remotes/origin/main HEAD
  git checkout -q -b feature
  commit_file "$repo" src/a.txt change "change"
  [ -n "$2" ] && commit_file "$repo" .conductor/pipeline.toml "# bumped
base = \"$2\"" "bump"
  stub=$(scratch_dir)
  write_stub "$stub"
  echo bob > "$stub/author"
  printf 'v0.24.0\nv0.25.0\nv0.25.1\nv0.26.0\nnightly\nv0.9.0\n' > "$stub/releases"
  trees=$(scratch_dir)
  for v in 0.24.0 0.25.0 0.25.1; do
    mkdir -p "$trees/$v/.conductor/agents" "$trees/$v/.conductor/scripts"
    echo same > "$trees/$v/.conductor/agents/review-style.md"
    echo "agent $v" > "$trees/$v/.conductor/agents/review-correctness.md"
    echo "other $v" > "$trees/$v/.conductor/agents/developer.md"
  done
  echo new > "$trees/0.25.1/.conductor/scripts/detect-x.sh"
}
run_pin() {
  run_script submit-review.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" CONDUCTOR_STUB_DIR="$trees" \
    GH_RETRY_DELAYS=0 PR_NUMBER=7 BASE_BRANCH=main FILE_OFF_DIFF=false PRIOR_OUTPUT="$APPROVED"
}
pin_body() { jq -r '.[-1].body' "$stub/reviews.json" 2>/dev/null || jq -r '.[-1][-1].body' "$stub/reviews.json"; }

case_begin "pin bump: COMMENT naming both versions, the in-between release and the changed review files"
pin_case 0.25.0 0.25.1
run_pin
assert_exit 0
assert_jq '.event == "COMMENT"'
body=$(pin_body)
case "$body" in *"### Pipeline base pin changed: 0.25.0 → 0.25.1"*) ;; *) fail "no pin heading: $body" ;; esac
case "$body" in *"releases/tag/v0.25.1)"*) ;; *) fail "no v0.25.1 link: $body" ;; esac
case "$body" in *"releases/tag/v0.25.0)"*|*"releases/tag/v0.26.0)"*) fail "links a release outside (0.25.0, 0.25.1]: $body" ;; esac
case "$body" in *"modified \`.conductor/agents/review-correctness.md\`"*) ;; *) fail "changed review agent not listed: $body" ;; esac
case "$body" in *"added \`.conductor/scripts/detect-x.sh\`"*) ;; *) fail "added review script not listed: $body" ;; esac
case "$body" in *developer.md*|*review-style.md*) fail "unchanged or non-review file listed: $body" ;; esac

case_begin "pin jump over several releases links each one in ascending order"
pin_case 0.24.0 0.25.1
run_pin
assert_exit 0
body=$(pin_body)
line=$(printf '%s\n' "$body" | grep '^Releases in between:')
case "$line" in
  *"[0.25.0]("*"[0.25.1]("*) ;;
  *) fail "releases not linked in order: $line" ;;
esac
case "$line" in *0.24.0*|*0.26.0*|*0.9.0*) fail "release outside the range: $line" ;; esac

case_begin "pipeline.toml edited without changing the pin: withheld approval, no pin section"
pin_case 0.25.0 0.25.0
run_pin
assert_exit 0
assert_jq '.event == "COMMENT"'
case "$(pin_body)" in *"Pipeline base pin"*) fail "pin section for an unchanged pin" ;; esac

case_begin "pipeline.toml untouched: approved as before, no pin section"
pin_case 0.25.0 ""
run_pin
assert_exit 0
assert_jq '.event == "APPROVE"'
case "$(pin_body)" in *"Pipeline base pin"*) fail "pin section without a pin change" ;; esac

case_begin "pin added: names the new version, no file list"
pin_case "" 0.25.1
run_pin
assert_exit 0
assert_jq '.event == "COMMENT"'
body=$(pin_body)
case "$body" in *"### Pipeline base pin added: 0.25.1"*) ;; *) fail "no pin-added heading: $body" ;; esac
case "$body" in *"Review files that changed"*) fail "file list for an added pin: $body" ;; esac

case_begin "base fetch failure: COMMENT, versions still named, the failure said"
pin_case 0.25.0 0.25.1
rm -rf "$trees/0.25.0"
run_pin
assert_exit 0
assert_jq '.event == "COMMENT"'
body=$(pin_body)
case "$body" in *"0.25.0 → 0.25.1"*"Couldn't compare the base trees"*) ;; *) fail "fetch failure not reported: $body" ;; esac

case_begin "releases lookup failure: falls back to the releases page"
pin_case 0.25.0 0.25.1
touch "$stub/releases_fail"
run_pin
assert_exit 0
assert_jq '.event == "COMMENT"'
body=$(pin_body)
case "$body" in *"Couldn't list releases; see https://github.com/devinrosen/conductor-ai/releases"*) ;; *) fail "no releases fallback: $body" ;; esac
case "$body" in *"modified \`.conductor/agents/review-correctness.md\`"*) ;; *) fail "file list lost when releases failed: $body" ;; esac

case_begin "a pin that isn't X.Y.Z never reaches conductor"
pin_case 0.25.0 '0.25.1; rm -rf x'
run_pin
assert_exit 0
assert_jq '.event == "COMMENT"'
case "$(pin_body)" in *"not a plain X.Y.Z"*) ;; *) fail "unparseable pin not reported" ;; esac

case_begin "pin removed: heading says so, no file list"
pin_case 0.25.0 ""
printf '# no pin\n' > .conductor/pipeline.toml
git add -A && git commit -q -m "drop pin"
run_pin
assert_exit 0
assert_jq '.event == "COMMENT"'
body=$(pin_body)
case "$body" in *"### Pipeline base pin removed"*) ;; *) fail "no pin-removed heading: $body" ;; esac
case "$body" in *"Review files that changed"*) fail "file list for a removed pin: $body" ;; esac

case_begin "pin bump with identical review files: says none changed"
pin_case 0.25.0 0.25.1
cp -R "$trees/0.25.0/.conductor/." "$trees/0.25.1/.conductor/"
rm -f "$trees/0.25.1/.conductor/scripts/detect-x.sh"
run_pin
assert_exit 0
case "$(pin_body)" in *"No review files changed in the base"*) ;; *) fail "empty diff not reported: $(pin_body)" ;; esac

case_begin "pin bump over the file cap: 60 listed, the rest counted"
pin_case 0.25.0 0.25.1
for i in $(seq 1 61); do echo "n$i" > "$trees/0.25.1/.conductor/scripts/detect-n$i.sh"; done
run_pin
assert_exit 0
body=$(pin_body)
listed=$(printf '%s\n' "$body" | grep -c '^- .* `\.conductor/')
# 62 changed files (61 new detect scripts + detect-x.sh + review-correctness.md = 63), 60 listed
case "$body" in *"… and 3 more"*) ;; *) fail "no overflow line: $body" ;; esac
[ "$listed" = 60 ] || fail "expected 60 listed files, got $listed"

case_begin "base fetch failure names the failing version and the cause"
pin_case 0.25.0 0.25.1
rm -rf "$trees/0.25.0"
run_pin
assert_exit 0
case "$(pin_body)" in *"conductor pipeline fetch 0.25.0"*) ;; *) fail "fetch reason lost: $(pin_body)" ;; esac
case "$(pin_body)" in *"unknown error"*) fail "reason fell back to unknown error" ;; esac

# git_shim MODE — a git on PATH that fails one call and runs the real git for the rest. The failing
# `git merge-base` can't be had from a real repo: the earlier `git diff A...HEAD` needs a merge base too.
#   merge-base  `git merge-base` fails
#   commit      `git rev-parse --verify ... ^{commit}` (pin_at's rev check) fails
git_shim() {
  real_git=$(command -v git)
  cat > "$stub/bin/git" <<SHIM
#!/usr/bin/env bash
case "$1:\$1" in
  merge-base:merge-base) echo "fatal: shim says no merge base" >&2; exit 1 ;;
  commit:rev-parse) case "\$*" in *'^{commit}'*) exit 1 ;; esac ;;
esac
exec "$real_git" "\$@"
SHIM
  chmod +x "$stub/bin/git"
}

case_begin "git merge-base fails: COMMENT with the fallback section and a stderr warning"
pin_case 0.25.0 0.25.1
git_shim merge-base
run_pin
assert_exit 0
assert_jq '.event == "COMMENT"'
body=$(pin_body)
case "$body" in *"Couldn't compute what changed in the base (git merge-base failed: fatal: shim says no merge base)"*"by hand"*) ;; *) fail "no fallback section with the reason: $body" ;; esac
case "$body" in *"Review files that changed"*) fail "file list despite the failure: $body" ;; esac
assert_stderr_contains "Warning: couldn't compute what changed in the base pin (git merge-base failed"

case_begin "pin_change_section fails (pin unreadable at a rev): COMMENT with the fallback section and a stderr warning"
pin_case 0.25.0 0.25.1
git_shim commit
run_pin
assert_exit 0
assert_jq '.event == "COMMENT"'
body=$(pin_body)
case "$body" in *"Couldn't compute what changed in the base (the pin could not be read at the merge base or at HEAD)"*) ;; *) fail "no fallback section with the reason: $body" ;; esac
assert_stderr_contains "Warning: couldn't compute what changed in the base pin (the pin could not be read"

finish
