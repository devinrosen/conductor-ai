#!/usr/bin/env bash
# lib-review-pipeline.sh — the single definition of "review pipeline files": the briefs,
# schemas, workflow and scripts that produce a conductor review. A PR that changes them was
# reviewed by its own changes.
# Sourced by submit-review.sh (withholds the approval and adds the self-review notice,
# #3293/#3297) and by check-pr-ready.sh (a sign_off doesn't cover commits that touch these
# files after the review it was given for, #3610), so the two can't drift.
# Changing this definition is itself a pipeline change, so the lib is on its own list.

REVIEW_PIPELINE_RE='^\.conductor/(agents/review-[^/]*\.md|schemas/review-[^/]*\.yaml|workflows/review-pr\.wf|scripts/(aggregate-reviews|fetch-pr-replies|submit-review|resolve-pr-base|detect-[^/]*|lib-diff-range|lib-gh-retry|lib-review-pipeline)\.sh)$'

# review_pipeline_files: read file names on stdin, print the review-pipeline ones.
review_pipeline_files() {
  grep -E "${REVIEW_PIPELINE_RE}" || true
}
