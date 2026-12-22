#!/usr/bin/env bash
# lib-review-delivery.sh — how the conductor review reaches a PR, and reading it back (#3626).
# Source this file: source "$(lib_path lib-review-delivery.sh)"
#
# A repo picks the delivery in .conductor/pipeline.toml:
#
#   [review]
#   delivery = "comment"   # "review" (default): a formal PR review
#                          # "comment": a PR issue comment carrying the conductor-review marker
#
# "comment" is for a repo whose reviews are posted under the PR author's own identity, where
# GitHub refuses an approval or a change request. submit-review.sh then posts the review as an
# issue comment and folds (minimizes as OUTDATED) the earlier conductor review comments instead
# of dismissing formal reviews.
#
# review_delivery
#   Prints "review" or "comment". REVIEW_DELIVERY in the environment wins; else `[review]
#   delivery` from ./.conductor/pipeline.toml (the worktree, the step's cwd) when that file
#   exists, else from ${CONDUCTOR_PIPELINE_REPO}/pipeline.toml; else "review". Any other value:
#   a message on stderr and exit 1.
#
# review_setting KEY DEFAULT
#   Prints "true" or "false" for a boolean `[review] KEY` (#3665): REVIEW_<KEY> in the
#   environment (upper-cased, e.g. REVIEW_SINCE_LAST_REVIEW) wins, then the same files as
#   review_delivery, else DEFAULT. An unreadable file or a value other than true/false (bare
#   or quoted) is a warning on stderr and gives DEFAULT: a section setting never fails a step.
#   Keys submit-review.sh reads: skipped_reviewers, since_last_review, coverage.
#   aggregate-reviews.sh reads warnings_block (#3722).
#
# review_rereview_after_conflict
#   Prints "resolution" or "full": what the re-review after an agent resolved a base conflict
#   covers (#4211). REVIEW_REREVIEW_AFTER_CONFLICT in the environment wins; else `[review]
#   rereview_after_conflict` from the same files as review_delivery; else "resolution". Any
#   other value: a message on stderr naming the key and exit 1.
#
# conductor_reviews OWNER/REPO PR
#   Prints a JSON array of the PR's conductor reviews in the REST review shape, whatever the
#   delivery, so a reader's jq doesn't change:
#     review:  the PR's reviews (GET .../pulls/PR/reviews), every one of them, as before.
#     comment: only the PR's issue comments carrying <!-- conductor-review -->, each as
#              {id, node_id, user: {login, type}, author_association, body, submitted_at,
#               created_at, html_url, state, commit_id}: a minimized (folded) comment has
#              state "DISMISSED", any other "COMMENTED"; commit_id comes from the body's
#              <!-- conductor-review-commit: SHA --> marker ("" without one).
#   The comments are read through GraphQL: the REST API doesn't say whether one is minimized.
#   GraphQL leaves the "[bot]" suffix off an app's login, so a Bot author's login gets it here,
#   as REST reports it and TRUSTED_REVIEW_BOTS names it; a User's login is unchanged (#3779).
#   Exits non-zero when the lookup fails or the setting is invalid.
#
# conductor_review_by_id OWNER/REPO PR ID
#   The one review (or review comment) with that id, in the same shape. Exits non-zero when
#   it can't be fetched or (comment delivery) isn't a conductor review comment of the PR.
#
# review_data_jq
#   Prints a jq definition to prepend to a jq program:
#     review_data   review object (REST review shape) -> the conductor-review-data payload
#                   submit-review.sh embeds in its body, or nothing without a marker. It reads
#                   the LAST marker, the one submit-review.sh appends, so a marker forged in the
#                   text before it loses (#3787). An unreadable last payload is an error, never
#                   a fallback to an earlier marker.
#
# review_payload_jq
#   Prints a jq program that reads a review object and outputs its review_data, or nothing when
#   that isn't a usable review (no blocking_findings array or boolean overall_approved).
#
# minimize_review_comment NODE_ID
#   Folds an issue comment (minimizeComment, classifier OUTDATED). Exits non-zero on failure.
#
# gh calls go through gh_retry when the caller has loaded lib-gh-retry.sh.
# Bash 3.2 compatible.

_review_delivery_gh() {
  if declare -F gh_retry >/dev/null 2>&1; then
    gh_retry gh "$@"
  else
    gh "$@"
  fi
}

# _review_toml_value FILE KEY — prints "=VALUE" for `[review] KEY` in FILE, nothing when the
# key is absent. A strict subset of TOML: comments, [table] headers, key = "str" / 'str' / bare.
# KEY is a plain [a-z_] name (it is used in a regex).
_review_toml_value() {
  awk -v q="'" -v key="$2" '
    { line = $0; sub(/^[ \t]+/, "", line) }
    line ~ /^#/ || line == "" { next }
    line ~ /^\[/ {
      t = line; sub(/^\[[ \t]*/, "", t); sub(/[ \t]*\].*$/, "", t); table = t; next
    }
    table == "review" && line ~ ("^" key "[ \t]*=") {
      v = line; sub("^" key "[ \t]*=[ \t]*", "", v)
      if (substr(v, 1, 1) == "\"") { v = substr(v, 2); sub(/".*$/, "", v) }
      else if (substr(v, 1, 1) == q) { v = substr(v, 2); sub(q ".*$", "", v) }
      else { sub(/[ \t]*(#.*)?$/, "", v) }
      print "=" v; exit
    }' "$1"
}

# _review_delivery_value FILE — `[review] delivery` in FILE, as _review_toml_value prints it.
_review_delivery_value() {
  _review_toml_value "$1" delivery
}

# _review_settings_file — the pipeline.toml the [review] settings come from: the worktree's
# (the step's cwd), else ${CONDUCTOR_PIPELINE_REPO}/pipeline.toml; nothing when neither exists.
_review_settings_file() {
  if [ -f ".conductor/pipeline.toml" ]; then
    printf '%s\n' ".conductor/pipeline.toml"
  elif [ -n "${CONDUCTOR_PIPELINE_REPO:-}" ] && [ -f "${CONDUCTOR_PIPELINE_REPO}/pipeline.toml" ]; then
    printf '%s\n' "${CONDUCTOR_PIPELINE_REPO}/pipeline.toml"
  fi
}

review_setting() {
  local key="$1" default="$2" env_name value origin file found=""
  env_name="REVIEW_$(printf '%s' "${key}" | tr '[:lower:]' '[:upper:]')"
  value="${!env_name:-}"
  origin="${env_name}"
  if [ -z "${value}" ]; then
    file=$(_review_settings_file)
    if [ -n "${file}" ]; then
      origin="${file}"
      if ! found=$(_review_toml_value "${file}" "${key}"); then
        echo "review settings: could not read ${file}; using ${key} = ${default}" >&2
        found=""
      fi
    fi
    value="${found#=}"
  fi
  case "${value}" in
    "") printf '%s\n' "${default}" ;;
    true|false) printf '%s\n' "${value}" ;;
    *)
      echo "review settings: ${origin}: [review] ${key} must be true or false, got \"${value}\"; using ${default}" >&2
      printf '%s\n' "${default}" ;;
  esac
}

review_delivery() {
  local value="" origin="REVIEW_DELIVERY" file="" found=""
  if [ -n "${REVIEW_DELIVERY:-}" ]; then
    value="${REVIEW_DELIVERY}"
  else
    file=$(_review_settings_file)
    if [ -n "${file}" ]; then
      origin="${file}"
      found=$(_review_delivery_value "${file}") || {
        echo "review delivery: could not read ${file}" >&2
        return 1
      }
    fi
    if [ -n "${found}" ]; then
      value="${found#=}"
    else
      value="review"
    fi
  fi
  case "${value}" in
    review|comment) printf '%s\n' "${value}" ;;
    *)
      echo "review delivery: ${origin}: [review] delivery must be \"review\" or \"comment\", got \"${value}\"" >&2
      return 1 ;;
  esac
}

review_rereview_after_conflict() {
  local value="" origin="REVIEW_REREVIEW_AFTER_CONFLICT" file="" found=""
  if [ -n "${REVIEW_REREVIEW_AFTER_CONFLICT:-}" ]; then
    value="${REVIEW_REREVIEW_AFTER_CONFLICT}"
  else
    file=$(_review_settings_file)
    if [ -n "${file}" ]; then
      origin="${file}"
      found=$(_review_toml_value "${file}" rereview_after_conflict) || {
        echo "review settings: could not read ${file}" >&2
        return 1
      }
    fi
    if [ -n "${found}" ]; then
      value="${found#=}"
    else
      value="resolution"
    fi
  fi
  case "${value}" in
    resolution|full) printf '%s\n' "${value}" ;;
    *)
      echo "review settings: ${origin}: [review] rereview_after_conflict must be \"resolution\" or \"full\", got \"${value}\"" >&2
      return 1 ;;
  esac
}

# The PR's issue comments through GraphQL (paginated), one node per line.
_review_comment_nodes() {
  local owner="${1%%/*}" name="${1#*/}" pr="$2"
  _review_delivery_gh api graphql --paginate \
    -F owner="${owner}" -F name="${name}" -F pr="${pr}" \
    -f query='
      query($owner: String!, $name: String!, $pr: Int!, $endCursor: String) {
        repository(owner: $owner, name: $name) {
          pullRequest(number: $pr) {
            comments(first: 100, after: $endCursor) {
              nodes {
                id
                databaseId
                isMinimized
                createdAt
                url
                body
                authorAssociation
                author { login __typename }
              }
              pageInfo { hasNextPage endCursor }
            }
          }
        }
      }' \
    --jq '.data.repository.pullRequest.comments.nodes[]'
}

# The jq that turns comment nodes (slurped; a page array is flattened) into review-shaped
# conductor reviews. The commit is the LAST marker in the body: submit-review.sh appends the
# real one at the end, so a marker forged earlier in a finding message loses.
# shellcheck disable=SC2016  # jq source, not shell
_REVIEW_COMMENT_JQ='
  [.[] | if type == "array" then .[] else . end
   | select((.body // "") | contains("<!-- conductor-review -->"))
   | {id: .databaseId, node_id: .id,
      user: {login: ((.author.login // "") as $l
                     | if .author.__typename == "Bot" and $l != "" and ($l | endswith("[bot]") | not)
                       then $l + "[bot]" else $l end),
             type: (.author.__typename // "")},
      author_association: (.authorAssociation // "NONE"),
      body: (.body // ""),
      submitted_at: .createdAt, created_at: .createdAt,
      html_url: .url,
      state: (if .isMinimized == true then "DISMISSED" else "COMMENTED" end),
      commit_id: ([(.body // "") | match("<!-- conductor-review-commit: ([0-9a-fA-F]{7,40}) -->"; "g") | .captures[0].string] | last // "")}]'

conductor_reviews() {
  local repo="$1" pr="$2" mode
  mode=$(review_delivery) || return 1
  if [ "${mode}" = "comment" ]; then
    _review_comment_nodes "${repo}" "${pr}" | jq -s "${_REVIEW_COMMENT_JQ}"
  else
    # One review per line (--jq), or one array per page: flatten either.
    _review_delivery_gh api --paginate "repos/${repo}/pulls/${pr}/reviews" --jq '.[]' \
      | jq -s '[.[] | if type == "array" then .[] else . end]'
  fi
}

conductor_review_by_id() {
  local repo="$1" pr="$2" id="$3" mode all one
  mode=$(review_delivery) || return 1
  if [ "${mode}" = "comment" ]; then
    all=$(conductor_reviews "${repo}" "${pr}") || return 1
    one=$(printf '%s' "${all}" | jq -c --arg id "${id}" 'first(.[] | select((.id | tostring) == $id)) // empty') || return 1
    if [ -z "${one}" ]; then
      echo "no conductor review comment ${id} on PR #${pr}" >&2
      return 1
    fi
    printf '%s\n' "${one}"
  else
    _review_delivery_gh api "repos/${repo}/pulls/${pr}/reviews/${id}"
  fi
}

review_data_jq() {
  cat <<'JQ'
def review_data:
  [(.body // "") | match("<!-- conductor-review-data:v1 ([A-Za-z0-9+/=]+) -->"; "g") | .captures[0].string]
  | last // empty | @base64d | fromjson;
JQ
}

review_payload_jq() {
  review_data_jq
  cat <<'JQ'
review_data
| select((.blocking_findings | type) == "array" and (.overall_approved | type) == "boolean")
JQ
}

minimize_review_comment() {
  gh api graphql -f id="$1" \
    -f query='mutation($id: ID!) { minimizeComment(input: {subjectId: $id, classifier: OUTDATED}) { minimizedComment { isMinimized } } }' \
    >/dev/null
}
