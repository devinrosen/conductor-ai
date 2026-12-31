#!/usr/bin/env bash
# lib-review-pipeline.sh — the single definition of "review pipeline files": the briefs,
# schemas, prompts, workflows and scripts that produce a conductor review. A PR that changes them
# was reviewed by its own changes.
# Sourced through lib-review-notice.sh, which review-notice.sh (review-pr's pipeline-notice step)
# and submit-review.sh's fallback use to withhold the approval and add the self-review notice
# (#3293/#3297/#3641), and by check-pr-ready.sh (a sign_off doesn't cover commits that touch these
# files after the review it was given for, #3610), so the two can't drift.
#
# A file is on the list when a change to it can change which reviewers run, what they are told,
# or the verdict (#4082). Walking everything review-pr.wf uses gives these groups:
# - Which reviewers run and on what diff: the detect-* scripts; select-reviewers (the subset and
#   the carried reviewers, #3720); review-scope (scope, since, scope_paths, review_head, #3627);
#   resolve-pr-base; lib-verify-config.sh, which the detect scripts read verify.toml through;
#   lib-diff-range.sh and lib-reviewers.sh (the reviewer table); and pipeline.toml, whose `base`
#   pin picks the reviewers (#3596; lib-review-notice.sh adds a section on what changed in the
#   base between the two pins). A repo's hook-reviewers.wf adds its reviewers and sets when they
#   run, and hook-before-review.wf runs before them; review-* steps in either join the verdict
#   (#4075, #4082).
# - What the reviewers are told: the review-* agents and schemas; the shared prompts every
#   reviewer gets through `with` (review-diff-scope, off-diff-findings, repo-context); and
#   fetch-previous-round and fetch-plan-decisions, whose previous_round and user_decisions go
#   into those prompts (#3465, #3484).
# - The verdict: validate-workflows (its reviewer-shaped result blocks), fetch-pr-replies,
#   accepted-tests and lib-removed-tests.sh (the tests a person accepted, #4312),
#   aggregate-reviews, lib-findings.sh, submit-review, review-notice and lib-review-notice.sh,
#   review-body-sections and lib-review-sections.sh, lib-pin-change.sh, lib-check-text.sh
#   (sourced into submit-review, so its code runs where the verdict is posted),
#   lib-review-issues.sh and lib-review-post.sh (what submit-review files, posts and dismisses,
#   #4729), lib-review-delivery.sh (how the review is delivered and read back) and
#   lib-trusted-review.sh (whose reviews count, #3626), lib-gh-retry.sh, and lib-pipeline-conductor.sh, which runs the
#   conductor that computes the verdict.
# - Which copy of every other file is loaded: lib-path.sh (#4075).
# Changing this definition is itself a pipeline change, so the lib is on its own list.
#
# verify.toml is not on the list: only its [review] table decides which reviewers run, so
# review_pipeline_files_in_range counts it as a change only when verify_review_table_change finds
# that table differs (#4082). A verify-only edit ([path_tests], [features], ...) needs no
# sign-off. Every caller that has a range of commits (the self-review notice, and
# check-pr-ready.sh's sign-off checks) uses that function, so they agree on the same change.
#
# Stated exceptions, which stay off on purpose: the prompts no review step uses
# (developer-context, writing-tickets, roundtable-context); check-pr-ready.sh and the
# verify-and-merge scripts, which gate the merge, not the review (acceptance-fix keeps its own
# list); and the workflows that call review-pr (iterate-pr, rereview-resolved-base, ...), which
# choose its inputs, not its reviewers or verdict. tests/test-review-pipeline-files.sh walks
# review-pr.wf, its hooks and every listed script, and fails when one starts using a file that is
# neither on this list nor on its own short exception list.
#
# The listed scripts match with no ending or any one ending (#4127): a base workflow names a
# script without its ending, so a repo's submit-review.py replaces submit-review.sh, and a
# change to it must need the same sign-off. Two endings (submit-review.sh.bak) don't match.

REVIEW_PIPELINE_RE='^\.conductor/(agents/review-[^/]*\.md|schemas/review-[^/]*\.yaml|prompts/(review-diff-scope|off-diff-findings|repo-context)\.md|workflows/(review-pr|hook-reviewers|hook-before-review)\.wf|pipeline\.toml|scripts/(aggregate-reviews|accepted-tests|lib-removed-tests|fetch-pr-replies|submit-review|resolve-pr-base|detect-[^/]*|select-reviewers|review-scope|fetch-previous-round|fetch-plan-decisions|validate-workflows|lib-diff-range|lib-findings|lib-gh-retry|lib-path|lib-pipeline-conductor|lib-reviewers|lib-review-pipeline|lib-pin-change|lib-review-delivery|lib-review-sections|lib-review-issues|lib-review-post|review-body-sections|lib-trusted-review|review-notice|lib-review-notice|lib-verify-config|lib-check-text|lib-env-value)(\.[A-Za-z0-9]+)?)$'

# The per-repo verify.toml, whose [review] table decides which conditional reviewers run.
REVIEW_VERIFY_TOML=".conductor/verify.toml"

# review_pipeline_files: read file names on stdin, print the review-pipeline ones.
review_pipeline_files() {
  grep -E "${REVIEW_PIPELINE_RE}" || true
}

# verify_review_table_change OLD_REV NEW_REV — whether the [review] table of
# .conductor/verify.toml differs between the two commits. Prints "changed", "unchanged", or
# "unchecked: <reason>" when the comparison can't run (no python3 or tomllib, a parse error, a
# rev that doesn't resolve); a caller treats "unchecked" as changed (fails closed). A file
# missing at a rev, or a file with no [review] table, counts as an empty table. Always returns 0.
verify_review_table_change() {
  local rev dir out
  dir=$(mktemp -d "${TMPDIR:-/tmp}/verify_review.XXXXXXXXXX") || {
    echo "unchecked: could not make a scratch directory"
    return 0
  }
  for rev in "$1" "$2"; do
    if ! git rev-parse --verify --quiet "${rev}^{commit}" >/dev/null 2>&1; then
      rm -rf "${dir}"
      echo "unchecked: ${rev} is not a commit"
      return 0
    fi
  done
  # A missing file leaves no copy, which the parser reads as an empty table.
  git show "$1:${REVIEW_VERIFY_TOML}" > "${dir}/old" 2>/dev/null || rm -f "${dir}/old"
  git show "$2:${REVIEW_VERIFY_TOML}" > "${dir}/new" 2>/dev/null || rm -f "${dir}/new"
  if ! command -v python3 >/dev/null 2>&1; then
    rm -rf "${dir}"
    echo "unchecked: python3 is not installed"
    return 0
  fi
  out=$(python3 -I - "${dir}/old" "${dir}/new" 2>&1 <<'PY'
import os, sys
try:
    import tomllib
except ImportError:
    print("unchecked: python3 has no tomllib (needs 3.11 or later)")
    sys.exit(0)
tables = []
for which, path in (("at the merge base", sys.argv[1]), ("at HEAD", sys.argv[2])):
    if not os.path.exists(path):
        tables.append({})
        continue
    try:
        with open(path, "rb") as f:
            data = tomllib.load(f)
    except (tomllib.TOMLDecodeError, UnicodeDecodeError) as e:
        print("unchecked: verify.toml %s does not parse (%s)" % (which, str(e).splitlines()[0][:200]))
        sys.exit(0)
    tables.append(data.get("review", {}))
print("changed" if tables[0] != tables[1] else "unchanged")
PY
)
  rm -rf "${dir}"
  case "${out}" in
    changed | unchanged | "unchecked: "*) printf '%s\n' "${out}" ;;
    *) echo "unchecked: the comparison failed ($(printf '%s' "${out}" | tail -1 | head -c 200))" ;;
  esac
  return 0
}

# review_pipeline_files_in_range OLD_REV NEW_REV — read file names on stdin (the files changed
# between the two commits), print the review-pipeline ones. Adds .conductor/verify.toml when it
# is among the names and its [review] table changed, or couldn't be compared (fails closed).
# review_pipeline_files alone never matches verify.toml (#4082).
review_pipeline_files_in_range() {
  local names result
  names=$(cat)
  printf '%s\n' "${names}" | review_pipeline_files
  if grep -qxF "${REVIEW_VERIFY_TOML}" <<< "${names}"; then
    result=$(verify_review_table_change "$1" "$2")
    [ "${result}" = "unchanged" ] || printf '%s\n' "${REVIEW_VERIFY_TOML}"
  fi
  return 0
}
