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
# posted_reviews OWNER/REPO PR [ID]
#   Reads the PR's conductor reviews, whatever the delivery, and sets two variables, so never
#   call it in a command substitution:
#     POSTED      the answer of `conductor pipeline posted-reviews` (#4125), which owns the format
#                 of a posted review: {newest_id, standing_id, ignored_untrusted, reviews}, with
#                 only the reviews of trusted authors (TRUSTED_REVIEW_BOTS), newest first.
#     POSTED_RAW  a JSON array of every review of the PR as REST returns it or, with comment
#                 delivery, every issue comment as a GraphQL node (REST doesn't say whether a
#                 comment is folded). A post's id in POSTED is its `.databaseId // .id` here.
#   With ID, both hold only that review or comment. Fails, with the reason on stderr, when the
#   lookup or the command fails, the setting is invalid, or ID isn't a conductor review.
#
# minimize_review_comment NODE_ID
#   Folds an issue comment (minimizeComment, classifier OUTDATED). Exits non-zero on failure.
#
# gh calls go through gh_retry when the caller has loaded lib-gh-retry.sh.
# Bash 3.2 compatible.

# shellcheck source=lib-pipeline-conductor.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); if [ -f "$d/lib-pipeline-conductor.sh" ]; then
  echo "$d/lib-pipeline-conductor.sh"; else lib_path lib-pipeline-conductor.sh; fi)"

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

# _review_posts OWNER/REPO PR ID DELIVERY — what gh returns: one post per line, or one array per
# page.
_review_posts() {
  if [ "$4" = "comment" ]; then
    _review_comment_nodes "$1" "$2"
  elif [ -n "$3" ]; then
    _review_delivery_gh api "repos/$1/pulls/$2/reviews/$3"
  else
    _review_delivery_gh api --paginate "repos/$1/pulls/$2/reviews" --jq '.[]'
  fi
}

posted_reviews() {
  local id="${3:-}" mode file rc=0
  POSTED=""
  POSTED_RAW="[]"
  mode=$(review_delivery) || return 1
  file=$(mktemp "${TMPDIR:-/tmp}/posted-reviews.XXXXXX") || return 1
  # gh prints an error's body on stdout, so its status is checked before anything reads that.
  _review_posts "$1" "$2" "${id}" "${mode}" > "${file}" || rc=1
  if [ "${rc}" -eq 0 ]; then
    POSTED_RAW=$(jq -sc --arg id "${id}" '
      [.[] | if type == "array" then .[] else . end
       | select($id == "" or ((.databaseId // .id | tostring) == $id))]' "${file}") || rc=1
  fi
  if [ "${rc}" -eq 0 ]; then
    printf '%s\n' "${POSTED_RAW}" > "${file}"
    if PC_STDIN_FILE="${file}" pipeline_conductor pipeline posted-reviews --delivery "${mode}" \
      "--trusted-bots=${TRUSTED_REVIEW_BOTS:-}"; then
      POSTED="${PC_OUT}"
    else
      echo "could not read the reviews of PR #$2: ${PC_ERR:-\`${PC_CMD_TEXT} pipeline posted-reviews\` failed (exit ${PC_RC})}" >&2
      rc=1
    fi
  fi
  rm -f "${file}"
  if [ "${rc}" -eq 0 ] && [ -n "${id}" ] \
    && jq -e '(.reviews | length) + .ignored_untrusted == 0' >/dev/null <<< "${POSTED}"; then
    [ "${mode}" = "comment" ] && mode="review comment"
    echo "no conductor ${mode} ${id} on PR #$2" >&2
    rc=1
  fi
  return "${rc}"
}

minimize_review_comment() {
  gh api graphql -f id="$1" \
    -f query='mutation($id: ID!) { minimizeComment(input: {subjectId: $id, classifier: OUTDATED}) { minimizedComment { isMinimized } } }' \
    >/dev/null
}
