#!/usr/bin/env bash
# lib-review-sections.sh unit cases: the review heading, the scope line, the skipped-reviewer
# roster, the in-PR off-diff split and the line tracing behind "Since the last review" (#3665).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1
source "$SCRIPTS/lib-review-sections.sh" || exit 1

case_begin "review_heading: changes requested outranks incomplete, incomplete outranks partial"
assert_eq "## Conductor Review Swarm — Changes Requested" "$(review_heading false true 2 6)" "blocking"
assert_eq "## Conductor Review Swarm — Incomplete" "$(review_heading true true 2 6)" "incomplete"
assert_eq "## Conductor Review Swarm — All Clear (partial: 2 of 6 reviewers skipped)" "$(review_heading true false 2 6)" "partial"
assert_eq "## Conductor Review Swarm — All Clear" "$(review_heading true false 0 6)" "full"
assert_eq "## Conductor Review Swarm — All Clear" "$(review_heading true false x 6)" "a bad count reads as none skipped"

case_begin "review_scope_line: full, incremental, singular counts and an unknown scope"
assert_eq "**Scope:** the full PR (3 files)" "$(review_scope_line full "" "" 3)" "full"
assert_eq "**Scope:** the full PR (1 file)" "$(review_scope_line full "" "" 1)" "full, one file"
assert_eq "**Scope:** the full PR" "$(review_scope_line full "" "" "")" "full, no count"
assert_eq "**Scope:** 2 commits since the last review (\`abcdef1\`, 4 files)" \
  "$(review_scope_line incremental abcdef1234567 2 4)" "incremental"
assert_eq "**Scope:** 1 commit since the last review (\`abcdef1\`, 1 file)" \
  "$(review_scope_line incremental abcdef1234567 1 1)" "incremental, singular"
assert_eq "**Scope:** the commits since the last review (\`abcdef1\`)" \
  "$(review_scope_line incremental abcdef1234567 "" "")" "incremental, no counts"
assert_eq "**Scope:** the commits since the last review" \
  "$(review_scope_line incremental '' 3 "")" "an empty since"
assert_eq "" "$(review_scope_line '' '' 1 1)" "unknown scope"
assert_eq "**Scope:** the base merge and its resolution since \`abcdef1\` (2 PR files)" \
  "$(review_scope_line incremental abcdef1234567 9 2 paths)" "limited to the PR's files (#4211)"
assert_eq "**Scope:** the base merge and its resolution since \`abcdef1\` (1 PR file)" \
  "$(review_scope_line incremental abcdef1234567 9 1 paths)" "limited, singular"
assert_eq "**Scope:** the base merge and its resolution" \
  "$(review_scope_line incremental '' "" "" paths)" "limited, no since or count"

case_begin "review_skipped_reviewers: a docs-only diff is partial, with the detector's context"
review_skipped_reviewers "Architecture, DRY Abstraction" false false false "No code or CI files"
assert_eq "4" "$REVIEW_SKIPPED_COUNT" "skipped"
assert_eq "6" "$REVIEW_REVIEWER_TOTAL" "total"
assert_eq "false" "$REVIEW_INCOMPLETE" "incomplete"
case "$REVIEW_SKIPPED_SECTION" in
  *"**Security** — skipped: the diff has no code or CI changes"*"**Test Coverage** — skipped"*"Decided by \`detect-file-types.sh\`: No code or CI files"*) ;;
  *) fail "section: $REVIEW_SKIPPED_SECTION" ;;
esac
case "$REVIEW_SKIPPED_SECTION" in *"Workflow Semantics"*) fail "Workflow Semantics listed: $REVIEW_SKIPPED_SECTION" ;; esac

case_begin "review_skipped_reviewers: everyone reported, CI-only security, and names matched loosely"
review_skipped_reviewers "Architecture, DRY Abstraction, Security, Performance, Error Handling, Test Coverage" true true false ""
assert_eq "0" "$REVIEW_SKIPPED_COUNT" "none skipped"
assert_eq "" "$REVIEW_SKIPPED_SECTION" "no section"
review_skipped_reviewers "security, error-handling" false true false ""
assert_eq "2" "$REVIEW_SKIPPED_COUNT" "Performance and Test Coverage skipped"
assert_eq "false" "$REVIEW_INCOMPLETE" "not incomplete"

case_begin "review_skipped_reviewers: a missing gated or workflow reviewer, or an unknown condition, is incomplete"
review_skipped_reviewers "Architecture" true true false ""
assert_eq "true" "$REVIEW_INCOMPLETE" "missing code reviewers"
review_skipped_reviewers "Architecture, Security, Performance, Error Handling, Test Coverage" true true true ""
assert_eq "true" "$REVIEW_INCOMPLETE" "missing Workflow Semantics"
assert_eq "0" "$REVIEW_SKIPPED_COUNT" "Workflow Semantics isn't counted as skipped"
case "$REVIEW_SKIPPED_SECTION" in *"**Workflow Semantics** — did not report although the diff has workflow changes"*) ;; *) fail "section: $REVIEW_SKIPPED_SECTION" ;; esac
review_skipped_reviewers "Architecture" unknown unknown false ""
assert_eq "true" "$REVIEW_INCOMPLETE" "unknown condition"
case "$REVIEW_SKIPPED_SECTION" in *"could not be checked for code changes"*) ;; *) fail "section: $REVIEW_SKIPPED_SECTION" ;; esac

# A repo on main, then a feature branch adding lines to a.txt and a new b.txt.
repo=$(scratch_repo)
cd "$repo" || die "cd failed"
commit_file "$repo" a.txt $'one\ntwo\nthree' init
commit_file "$repo" old.txt old init2
git update-ref refs/remotes/origin/main HEAD
git checkout -q -b feature
commit_file "$repo" a.txt $'one\ntwo\nthree\nfour\nfive' "grow a"
commit_file "$repo" b.txt $'b1\nb2' "add b"
git rm -q old.txt && git commit -q -m "drop old"

case_begin "pr_changed_lines_json: added ranges per file, deletions add nothing"
changed=$(pr_changed_lines_json origin/main)
assert_eq '{"a.txt":[[4,5]],"b.txt":[[1,2]]}' "$(printf '%s' "$changed" | jq -cS .)" "ranges"
if pr_changed_lines_json origin/nope >/dev/null 2>&1; then fail "a bad base ref succeeded"; fi

case_begin "split_off_diff_findings: in-PR notes, duplicates of blocking findings, the rest stays off-diff"
prior='{"blocking_findings":[{"file":"b.txt","line":9,"reviewer":"Security"}],
  "off_diff_findings":[{"file":"a.txt","line":4,"reviewer":"Performance"},{"file":"a.txt","line":2,"reviewer":"Performance"},
    {"file":"b.txt","line":2,"reviewer":"Security"},{"file":"b.txt","line":"x","reviewer":"DRY"}]}'
out=$(split_off_diff_findings "$prior" "$changed")
assert_eq '[["a.txt",4]]' "$(printf '%s' "$out" | jq -c '[.in_pr_off_diff_findings[] | [.file, .line]]')" "in-PR notes"
assert_eq '[["b.txt",2]]' "$(printf '%s' "$out" | jq -c '[.off_diff_duplicates[] | [.file, .line]]')" "duplicates"
assert_eq '[["a.txt",2],["b.txt","x"]]' "$(printf '%s' "$out" | jq -c '[.off_diff_findings[] | [.file, .line]]')" "still off-diff"

case_begin "finding_line_change: the commit that changed the line, nothing when unchanged, 1 when untraceable"
prev=$(git rev-parse HEAD)
commit_file "$repo" a.txt $'zero\none\nTWO\nthree\nfour\nfive' "edit a"
edit=$(git rev-parse --short HEAD)
assert_eq "$edit" "$(finding_line_change "$prev" a.txt 2)" "line 2 changed (and moved)"
assert_eq "" "$(finding_line_change "$prev" a.txt 3)" "line 3 only moved"
finding_line_change "$prev" a.txt notanumber >/dev/null 2>&1 && fail "a bad line number traced"
finding_line_change "$prev" a.txt 99 >/dev/null 2>&1 && fail "a line past the end traced"

case_begin "since_review_entry: each outcome"
f() { jq -nc --arg f "$1" --argjson l "$2" --arg r "$3" '{file: $f, line: $l, reviewer: $r}'; }
agg='{"blocking_findings":[{"file":"b.txt","line":12,"reviewer":"Security"},{"file":"a.txt","line":1,"reviewer":"Architecture","also_raised_by":["DRY Abstraction"]}],
  "answered_findings":[{"file":"b.txt","line":1,"reviewer":"Performance","answered_by":"alice"}],
  "decided_findings":[{"file":"b.txt","line":2,"reviewer":"Test Coverage","decision":3}],
  "nonblocking_warnings":[{"file":"c.txt","line":4,"reviewer":"Performance","severity":"warning"}],
  "unverified_findings":[{"file":"c.txt","line":30,"reviewer":"Test Coverage","carried_from":"abcdef01","last_change":"1234abc"},
                         {"file":"c.txt","line":50,"reviewer":"Architecture","carried_from":"abcdef01"},
                         {"file":"c.txt","line":70,"reviewer":"Architecture","carried_from":"abcdef01","in_other_file":true}],
  "fixed_elsewhere_findings":[{"file":"c.txt","line":90,"reviewer":"Test Coverage","carried_from":"abcdef01","reason":"c_test.sh covers it"},
                              {"file":"c.txt","line":110,"reviewer":"Test Coverage","carried_from":"abcdef01","reason":""}]}'
held='{"accepted_findings":[{"file":"b.txt","line":7,"reviewer":"Security","message":"m","accepted_by":"devin","accepted_commit":"abcdef0"}],"blocking_findings":[{"file":"b.txt","line":7,"reviewer":"Security","message":"another"}]}'
said() { jq -c --arg m "$1" '.message = $m' <<< "$(f b.txt 7 Security)"; }
assert_eq "- **Accepted by a person:** \`b.txt:7\` (Security) — by devin at abcdef0" \
  "$(since_review_entry "$(said "Still open from the previous review (1234567): x. m")" "$held" "$prev")" "an accepted finding (#4520)"
assert_eq "- **Still open:** \`b.txt:7\` (Security)" "$(since_review_entry "$(said another)" "$held" "$prev")" "a new one at its line"
assert_eq "- **Still open:** \`b.txt:5\` (Security)" "$(since_review_entry "$(f b.txt 5 Security)" "$agg" "$prev")" "same reviewer within 10 lines"
assert_eq "- **Still open:** \`a.txt:1\` (DRY Abstraction)" "$(since_review_entry "$(f a.txt 1 'DRY Abstraction')" "$agg" "$prev")" "merged into another reviewer's finding"
assert_eq "- **Answered:** \`b.txt:1\` (performance) — by alice" "$(since_review_entry "$(f b.txt 1 performance)" "$agg" "$prev")" "answered"
assert_eq "- **Decided at the plan gate:** \`b.txt:2\` (Test Coverage) — decision 3" "$(since_review_entry "$(f b.txt 2 'Test Coverage')" "$agg" "$prev")" "decided"
assert_eq "- **Still open, not blocking (warning):** \`c.txt:6\` (Performance)" "$(since_review_entry "$(f c.txt 6 Performance)" "$agg" "$prev")" "now a non-blocking warning (#3722)"
assert_eq "- **Possibly fixed, not re-raised:** \`c.txt:30\` (Test Coverage) — may be fixed in 1234abc" \
  "$(since_review_entry "$(f c.txt 30 'Test Coverage')" "$agg" "$prev")" "unverified, with the last change (#3749)"
assert_eq "- **Possibly fixed, not re-raised:** \`c.txt:50\` (Architecture) — may be fixed in abcdef01" \
  "$(since_review_entry "$(f c.txt 50 Architecture)" "$agg" "$prev")" "unverified, falling back to the carried-from commit"
assert_eq "- **Possibly fixed, not re-raised:** \`c.txt:70\` (Architecture) — may be fixed in another file since abcdef01" \
  "$(since_review_entry "$(f c.txt 70 Architecture)" "$agg" "$prev")" "unverified, the fix possibly in another file (#3783)"
assert_eq "- **Fixed:** \`c.txt:90\` (Test Coverage) — in another file: c_test.sh covers it" \
  "$(since_review_entry "$(f c.txt 90 'Test Coverage')" "$agg" "$prev")" "fixed in another file (#3783)"
assert_eq "- **Fixed:** \`c.txt:110\` (Test Coverage) — in another file" \
  "$(since_review_entry "$(f c.txt 110 'Test Coverage')" "$agg" "$prev")" "fixed in another file, no reason"
ruled='{"blocking_findings":[{"file":"c.txt","line":38,"reviewer":"DRY Abstraction"}],
  "resolved_findings":[{"file":"c.txt","line":40,"reviewer":"DRY Abstraction","carried_from":"abcdef01","reason":"one per enum\nstays"},
                       {"file":"b.txt","line":40,"reviewer":"Security","carried_from":"abcdef01","reason":""}]}'
assert_eq "- **Resolved:** \`c.txt:40\` (DRY Abstraction) — the reviewer: one per enum stays" \
  "$(since_review_entry "$(f c.txt 40 'DRY Abstraction')" "$ruled" "$prev")" "ruled resolved, with an open finding of the same reviewer nearby (#4689)"
assert_eq "- **Resolved:** \`b.txt:40\` (Security) — the reviewer says so" \
  "$(since_review_entry "$(f b.txt 40 Security)" "$ruled" "$prev")" "ruled resolved, no reason"
assert_eq "- **Still open:** \`c.txt:38\` (DRY Abstraction)" \
  "$(since_review_entry "$(f c.txt 38 'DRY Abstraction')" "$ruled" "$prev")" "the open finding beside it"
assert_eq "- **Fixed:** \`a.txt:2\` (Error Handling) — in $edit" "$(since_review_entry "$(f a.txt 2 'Error Handling')" "$agg" "$prev")" "fixed"
assert_eq "- **Resolved:** \`a.txt:3\` (Error Handling) — no longer reported; $edit changed the file, not that line" \
  "$(since_review_entry "$(f a.txt 3 'Error Handling')" "$agg" "$prev")" "file changed elsewhere"
assert_eq "- **Resolved:** \`b.txt:1\` (Error Handling) — no longer reported, and no commit since the last review touched that file" \
  "$(since_review_entry "$(f b.txt 1 'Error Handling')" "$agg" "$prev")" "untouched file"
assert_eq "- **Resolved:** \`b.txt:1\` (Error Handling) — no longer reported (could not look up the fixing commit)" \
  "$(since_review_entry "$(f b.txt 1 'Error Handling')" "$agg" "0000000000000000000000000000000000000000" 2>/dev/null)" "unknown previous head"
assert_eq "- **Unknown:** \`a.txt:2\` (Error Handling) (could not determine its state)" \
  "$(since_review_entry "$(f a.txt 2 'Error Handling')" 'not json' "$prev" 2>/dev/null)" "a failed state lookup is Unknown, not Resolved"

finish
