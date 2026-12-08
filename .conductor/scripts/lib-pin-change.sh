#!/usr/bin/env bash
# lib-pin-change.sh — what changed in the pipeline base when a PR moves the `base` pin of
# .conductor/pipeline.toml (#3596). Sourced by submit-review.sh, which adds the section to the
# self-review notice. Needs lib-gh-retry.sh and lib-review-pipeline.sh sourced first.
#
# It uses only `conductor pipeline fetch --json` (installed since 0.24.0) and `gh api`, so it works
# with any conductor that can read a pin. Every failure degrades the section's text; none fails
# the step. The pins come from the PR branch, so they are checked against X.Y.Z before they reach
# a command, a URL or the markdown.

# Coupled to BASE_OWNER/BASE_REPO in conductor-core/src/pipeline/mod.rs.
PIN_CHANGE_RELEASES_REPO="devinrosen/conductor-ai"
PIN_CHANGE_FILE_CAP=60

# pin_at REV: the `base` value of .conductor/pipeline.toml at REV. Prints nothing when the file
# or key is missing, and PIN_UNPARSEABLE when the value isn't X.Y.Z. Returns 1 when REV doesn't
# resolve to a commit, so a bad rev is not mistaken for "no pin".
pin_at() {
  local raw
  git rev-parse --verify --quiet "$1^{commit}" >/dev/null 2>&1 || return 1
  raw=$(git show "$1:.conductor/pipeline.toml" 2>/dev/null \
    | sed -n 's/^[[:space:]]*base[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' | head -1)
  [ -z "$raw" ] && return 0
  if printf '%s' "$raw" | grep -qE '^[0-9]+\.[0-9]+\.[0-9]+$'; then
    printf '%s\n' "$raw"
  else
    printf 'PIN_UNPARSEABLE\n'
  fi
}

# base_tree VERSION: print the cached `.conductor` dir's root (the fetched tree) for VERSION.
# On failure returns 1 and prints the reason instead of a path (the caller runs this in `$(...)`,
# so a variable set here would be lost).
base_tree() {
  local out err_file path
  err_file=$(mktemp "${TMPDIR:-/tmp}/pin_change_err.XXXXXXXXXX")
  if ! out=$(conductor pipeline fetch "$1" --json 2>"$err_file"); then
    local msg
    msg="conductor pipeline fetch $1 failed: $(head -c 200 "$err_file" | tr '\n' ' ')"
    rm -f "$err_file"
    printf '%s\n' "$msg"
    return 1
  fi
  rm -f "$err_file"
  path=$(printf '%s' "$out" | jq -r '.path // empty' 2>/dev/null)
  if [ -z "$path" ] || [ ! -d "$path" ]; then
    printf '%s\n' "conductor pipeline fetch $1 gave no usable path"
    return 1
  fi
  printf '%s\n' "$path"
}

# _tree_files DIR: relative paths of the files under DIR/.conductor, as `.conductor/...`.
_tree_files() {
  [ -d "$1/.conductor" ] || return 0
  (cd "$1" && find .conductor -type f | sed 's|^\./||')
}

# changed_review_files OLD_DIR NEW_DIR: `modified|added|removed<TAB>path` for each review-pipeline
# file that differs between the trees, sorted by path.
changed_review_files() {
  local f
  { _tree_files "$1"; _tree_files "$2"; } | sort -u | review_pipeline_files | while IFS= read -r f; do
    if [ -f "$1/$f" ] && [ -f "$2/$f" ]; then
      cmp -s "$1/$f" "$2/$f" || printf 'modified\t%s\n' "$f"
    elif [ -f "$2/$f" ]; then
      printf 'added\t%s\n' "$f"
    elif [ -f "$1/$f" ]; then
      printf 'removed\t%s\n' "$f"
    fi
  done
}

# release_range FROM TO < tags: the vX.Y.Z tags on stdin in (min, max] of the two versions,
# ascending, one version per line without the `v`. Numeric, so 0.9.0 < 0.10.0.
release_range() {
  jq -Rr --arg a "$1" --arg b "$2" '
    def key: split(".") | map(tonumber);
    ($a | key) as $x | ($b | key) as $y
    | (if $x < $y then [$x, $y] else [$y, $x] end) as $r
    | select(test("^v[0-9]+\\.[0-9]+\\.[0-9]+$"))
    | ltrimstr("v") | {v: ., k: key}
    | select(.k > $r[0] and .k <= $r[1]) | [.k, .v]
  ' | jq -sr 'sort_by(.[0]) | .[] | .[1]' 2>/dev/null
}

# releases_between FROM TO: releases of conductor-ai in (FROM, TO], from the GitHub API.
# Returns 1 when the list can't be fetched.
releases_between() {
  local tags
  tags=$(gh_retry gh api "repos/${PIN_CHANGE_RELEASES_REPO}/releases" --paginate --jq '.[].tag_name' 2>/dev/null) || return 1
  printf '%s\n' "$tags" | release_range "$1" "$2"
}

_release_links() { # versions on stdin
  local v first=1
  while IFS= read -r v; do
    [ -z "$v" ] && continue
    [ "$first" = 1 ] || printf ', '
    first=0
    printf '[%s](https://github.com/%s/releases/tag/v%s)' "$v" "$PIN_CHANGE_RELEASES_REPO" "$v"
  done
}

# pin_change_section MERGE_BASE_REV HEAD_REV: markdown for a changed pin; nothing when the pin
# is the same on both sides or absent on both.
pin_change_section() {
  local old new releases links changed n tree_old tree_new reason releases_url
  if ! old=$(pin_at "$1") || ! new=$(pin_at "$2"); then
    printf "### Pipeline base pin\n\nCouldn't read the pin: %s or %s is not a commit here.\n" "$1" "$2"
    return 1
  fi
  [ "$old" = "$new" ] && return 0
  releases_url="https://github.com/${PIN_CHANGE_RELEASES_REPO}/releases"

  if [ "$old" = "PIN_UNPARSEABLE" ] || [ "$new" = "PIN_UNPARSEABLE" ]; then
    printf '### Pipeline base pin changed\n\nThe `base` pin is not a plain X.Y.Z version on one side (%s → %s), so the base files could not be compared.\n' \
      "${old:-none}" "${new:-none}"
    return 0
  fi
  if [ -z "$new" ]; then
    printf '### Pipeline base pin removed\n\nThe repo no longer pins a base (was %s), so it stops using the base review pipeline files.\n' "$old"
    return 0
  fi
  if [ -z "$old" ]; then
    printf '### Pipeline base pin added: %s\n\nThere is no earlier pin to compare with. Release: [%s](https://github.com/%s/releases/tag/v%s)\n' \
      "$new" "$new" "$PIN_CHANGE_RELEASES_REPO" "$new"
    return 0
  fi

  printf '### Pipeline base pin changed: %s → %s\n\n' "$old" "$new"

  if releases=$(releases_between "$old" "$new"); then
    links=$(printf '%s\n' "$releases" | _release_links)
    if [ -n "$links" ]; then
      printf 'Releases in between: %s\n\n' "$links"
    else
      printf 'No releases found between the two versions: %s\n\n' "$releases_url"
    fi
  else
    printf "Couldn't list releases; see %s\n\n" "$releases_url"
  fi

  reason=""
  tree_old=$(base_tree "$old") && tree_new=$(base_tree "$new") || reason="${tree_new:-$tree_old}"
  if [ -z "$reason" ]; then
    changed=$(changed_review_files "$tree_old" "$tree_new")
    if [ -z "$changed" ]; then
      printf 'No review files changed in the base between the two versions.\n'
    else
      n=$(printf '%s\n' "$changed" | wc -l | tr -d ' ')
      printf 'Review files that changed in the base between the two versions (%s):\n\n' "$n"
      printf '%s\n' "$changed" | head -n "$PIN_CHANGE_FILE_CAP" | while IFS=$'\t' read -r kind path; do
        printf -- '- %s `%s`\n' "$kind" "$path"
      done
      [ "$n" -gt "$PIN_CHANGE_FILE_CAP" ] && printf -- '- … and %s more\n' "$((n - PIN_CHANGE_FILE_CAP))"
    fi
  else
    printf "Couldn't compare the base trees (%s).\n" "$reason"
  fi
  return 0
}
