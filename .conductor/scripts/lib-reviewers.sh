#!/usr/bin/env bash
# lib-reviewers.sh — the review swarm's reviewer table and naming rules, shared by
# aggregate-reviews.sh, disputed-reviewers.sh and select-reviewers.sh (#3720).
# Source this file: source "$(lib_path lib-reviewers.sh)"
#
# reviewers_jq
#   Prints jq definitions to prepend to a jq program:
#     reviewers         known step name -> {name, labels} (display name and off-diff labels)
#     is_reviewer_step  whether a step name is a reviewer: every review-* step except
#                       review-reply-check and review-aggregator, plus validate-workflows.
#                       Mirrored in conductor-core/src/workflow/reviewer_convention.rs and
#                       conductor-core/src/pipeline/review_state/reviewers.rs (which
#                       aggregate-reviews.sh uses, #3707); change them together.
#     derived_name      "review-db-migrations" -> "DB Migrations" (for an unlisted reviewer)
#     reviewer_info     step name -> {name, labels}, from the table or derived
#     reviewer_step     display name -> step name: the table's reverse lookup first (so
#                       "Workflow Validation" is validate-workflows), else "review-" plus the
#                       lower-cased name with spaces as "-". A name that already is a reviewer
#                       step name is kept. "" when the result is not a reviewer step (the
#                       aggregator's synthetic "Aggregator" findings).
#
# review_payload_jq
#   Prints a jq program that reads a conductor review object (REST review shape) and outputs
#   the conductor-review-data payload submit-review.sh embeds in its body, or nothing when the
#   body has none or it is unreadable (no blocking_findings array or boolean overall_approved).
# Bash 3.2 compatible.

reviewers_jq() {
  cat <<'JQ'
# Known step name -> display name and off-diff labels. Also in
# conductor-core/src/pipeline/review_state/reviewers.rs (REVIEWERS); change both together.
# Reviewers not listed here are still
# aggregated, with a derived name and the enhancement label (see reviewer_info). A new label
# must also go into OFF_DIFF_LABEL_ALLOWLIST in submit-review.sh, or it is dropped when filing.
def reviewers: {
  "review-architecture":       {name: "Architecture",       labels: ["refactor"]},
  "review-dry-abstraction":    {name: "DRY Abstraction",    labels: ["refactor"]},
  "review-security":           {name: "Security",           labels: ["security"]},
  "review-performance":        {name: "Performance",        labels: ["enhancement"]},
  "review-error-handling":     {name: "Error Handling",     labels: ["bug"]},
  "review-test-coverage":      {name: "Test Coverage",      labels: ["enhancement"]},
  "review-db-migrations":      {name: "DB Migrations",      labels: ["bug"]},
  "review-workflow-semantics": {name: "Workflow Semantics", labels: ["bug"]},
  "review-doc-accuracy":       {name: "Doc Accuracy",       labels: ["documentation"]},
  "validate-workflows":        {name: "Workflow Validation", labels: ["bug"]}
};
# review-* steps that are not reviewers. This list is mirrored in
# conductor-core/src/workflow/reviewer_convention.rs; change both together.
def is_reviewer_step:
  (. == "validate-workflows")
  or (startswith("review-") and (. | IN("review-reply-check", "review-aggregator") | not));
# "review-db-migrations" -> "DB Migrations": words of 2 or fewer letters are upper-cased.
def derived_name:
  ltrimstr("review-") | split("-") | map(select(. != ""))
  | map(if length <= 2 then ascii_upcase else (.[0:1] | ascii_upcase) + .[1:] end)
  | join(" ");
def reviewer_info:
  reviewers[.] // {name: derived_name, labels: ["enhancement"]};
# "Performance" -> "review-performance"; "" when the name is not a reviewer's.
def reviewer_step:
  (tostring | gsub("^\\s+|\\s+$"; "")) as $n
  | if $n == "" then ""
    elif ($n | is_reviewer_step) then $n
    elif ($n | startswith("review-")) then ""
    else
      (([ reviewers | to_entries[] | select(.value.name == $n) | .key ] | first)
       // ("review-" + ($n | ascii_downcase | gsub("\\s+"; "-"))))
      | if is_reviewer_step then . else "" end
    end;
JQ
}

review_payload_jq() {
  cat <<'JQ'
(.body // "") | capture("<!-- conductor-review-data:v1 (?<d>[A-Za-z0-9+/=]+) -->").d
| @base64d | fromjson
| select((.blocking_findings | type) == "array" and (.overall_approved | type) == "boolean")
JQ
}
