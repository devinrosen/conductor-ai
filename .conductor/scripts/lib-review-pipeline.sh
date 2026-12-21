#!/usr/bin/env bash
# lib-review-pipeline.sh — the single definition of "review pipeline files": the briefs,
# schemas, workflows and scripts that produce a conductor review. A PR that changes them was
# reviewed by its own changes.
# Sourced through lib-review-notice.sh, which review-notice.sh (review-pr's pipeline-notice step)
# and submit-review.sh's fallback use to withhold the approval and add the self-review notice
# (#3293/#3297/#3641), and by check-pr-ready.sh (a sign_off doesn't cover commits that touch these
# files after the review it was given for, #3610), so the two can't drift.
# pipeline.toml is on the list because its `base` pin picks the reviewers (#3596); lib-review-notice.sh
# adds a section on what changed in the base between the two pins.
# lib-review-delivery.sh decides how the review is posted and read back, and lib-trusted-review.sh
# whose reviews count (#3626).
# lib-pipeline-conductor.sh runs the conductor that computes the verdict, lib-reviewers.sh holds the
# reviewer table, lib-path.sh decides which copy of every other library is loaded, and a repo's
# hook-reviewers.wf adds its reviewers and sets when they run (#4075).
# Changing this definition is itself a pipeline change, so the lib is on its own list.
# The listed scripts match with no ending or any one ending (#4127): a base workflow names a
# script without its ending, so a repo's submit-review.py replaces submit-review.sh, and a
# change to it must need the same sign-off. Two endings (submit-review.sh.bak) don't match.

REVIEW_PIPELINE_RE='^\.conductor/(agents/review-[^/]*\.md|schemas/review-[^/]*\.yaml|workflows/(review-pr|hook-reviewers)\.wf|pipeline\.toml|scripts/(aggregate-reviews|fetch-pr-replies|submit-review|resolve-pr-base|detect-[^/]*|lib-diff-range|lib-findings|lib-gh-retry|lib-path|lib-pipeline-conductor|lib-reviewers|lib-review-pipeline|lib-pin-change|lib-review-delivery|lib-review-sections|review-body-sections|lib-trusted-review|review-notice|lib-review-notice)(\.[A-Za-z0-9]+)?)$'

# review_pipeline_files: read file names on stdin, print the review-pipeline ones.
review_pipeline_files() {
  grep -E "${REVIEW_PIPELINE_RE}" || true
}
