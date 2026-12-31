#!/usr/bin/env bash
# lib-pr-ready.sh — the decision of the merge check, for check-pr-ready.sh (#4126). The rules,
# `pr-ready-rules`, make it from the facts, and `conductor pipeline pr-ready-check` puts the fixed
# floor under them. pipeline/README.md describes both documents.
# Source it after lib-path.sh, lib-pr-facts.sh and lib-pipeline-conductor.sh; it defines functions and
# runs nothing. The caller defines refuse and fail.
#
# decide
#   Reads the facts again (read_facts) and sets DECISION to the decision that counts. The rules are
#   the file lib_path finds, so a repo's own replaces the base's. They get the facts on stdin and
#   print a decision. Ends the script with fail when no conductor can do its part.
# decided JQ        Prints what the filter JQ gives for DECISION, as `jq -r` does.
# is_decision KIND  Is that the decision?
#
# print_notes FROM
#   Prints the decision's reasons from number FROM on (0 is the first) as notes on stderr, without
#   the queue's phrase for a sign-off, which only the refusal itself may have.
# end_refused [SUFFIX]
#   Ends the script for a refusal: the first reason last on stderr, the others before it as notes.
#   SUFFIX, what became of a rerun, follows a reason of the rule required_checks. A reason of the rule fact_unreadable or verify_recipe is an error (fail), any other a
#   deliberate stop (refuse). Only fact_unreadable shows what the failed reads said, since the queue
#   retries a merge on gh_retry's gave-up line.
#
# emit MARKER SHA CONTEXT [SINCE] [CONFLICT_FILES] [SCOPE] [BASE_DEFERRED]
#   Prints the step's result (see check-pr-ready.sh), with CI_RERUN_CONTEXT, what became of a rerun,
#   after CONTEXT. Needs CHECKS, and find_merged_from.
# Bash 3.2 compatible; needs jq, and python3 for rules in Python.

DECISION=""

decide() {
  local rules rc=0
  read_facts || fail "${FACTS_ERROR}"
  printf '%s\n' "${FACTS}" >"${FACTS_DIR}/facts.json"
  rules=$(lib_path pr-ready-rules) || fail "could not find the merge check's rules, pr-ready-rules"
  case "${rules}" in
    # Isolated, and without a __pycache__ in the checkout or the base.
    *.py) python3 -I -B "${rules}" ;;
    *) lib_run "${rules}" ;;
  esac <"${FACTS_DIR}/facts.json" >"${FACTS_DIR}/rules.json" || rc=$?
  if ! pipeline_conductor pipeline pr-ready-check --facts "${FACTS_DIR}/facts.json" \
    --decision "${FACTS_DIR}/rules.json" --rules "${rules}" --rules-exit "${rc}"; then
    if pipeline_conductor_unavailable; then
      fail "this conductor can't check the decision about the merge (it needs 0.53.0 or later)"
    fi
    fail "could not check the decision about the merge: $(printf '%s\n' "${PC_ERR}" | tail -n 1 | cut -c1-300)"
  fi
  DECISION=$(jq -ce '.decision' <<<"${PC_OUT}") || fail "the checked decision about the merge is unreadable"
}

decided() { jq -r "$1" <<<"${DECISION}"; }
is_decision() { [ "$(decided '.decision')" = "$1" ]; }

print_notes() {
  jq -r --argjson from "$1" '.reasons[$from:][].text | gsub("\\s+"; " ")
    | gsub("person must approve"; "person has to approve"; "i") | "Note: \(.)"' <<<"${DECISION}" >&2
}

end_refused() {
  local name
  print_notes 1
  case "$(decided '.reasons[0].rule')" in
    required_checks) refuse "$(decided '.reasons[0].text')${1:-}" ;;
    fact_unreadable)
      for name in pr default_branch reviews checks base_fetch; do
        held_ok "${name}" || show_held "${name}"
      done
      fail "$(decided '.reasons[0].text')" ;;
    verify_recipe) fail "$(decided '.reasons[0].text')" ;;
    *) refuse "$(decided '.reasons[0].text')" ;;
  esac
}

emit() {
  find_merged_from
  printf '%s\n' "${DECISION}" >"${FACTS_DIR}/decision.json"
  # The questions go through a file: a PR can have more file names than an argument holds.
  jq -n --slurpfile facts "${FACTS_DIR}/facts.json" --slurpfile decision "${FACTS_DIR}/decision.json" \
    --arg marker "$1" --arg sha "$2" --arg context "$3" --arg rerun "${CI_RERUN_CONTEXT}" --arg since "${4:-}" --arg conflicts "${5:-}" \
    --arg scope "${6:-incremental}" --arg deferred "${7:-false}" --arg from "${MERGED_FROM}" \
    --arg required "$(jq -r '[.[].name] | join(",")' <<<"${CHECKS}")" '
    $facts[0] as $f | ($decision[0].ask // []) as $ask
    | ([$ask[] | select(.kind == "pipeline_change")] | first) as $change
    # Only these two results are about the head the review is on.
    | (if $marker == "pr_ready" or $marker == "checks_pending"
       then [$ask[] | select(.kind == "removed_test")
             | .finding + {line: (.finding.line // 0), earlier: (.earlier | if . == null then null
                 else .file_changed |= (if . == null then "unknown" else tostring end) end)}]
         + [$ask[] | select(.kind == "accepted_finding")
             | .finding + {line: (.finding.line // 0), kind, earlier}]
       else [] end) as $findings
    # A sign-off from an earlier run that still covers the head: the gate does not ask again (#4649).
    | ($f.sign_off.covers_head // {}) as $covers
    | (if $change != null and $f.request.ask_sign_off and ($f.request.after_gate or $f.request.dry_run | not)
         and ($covers.kind == "exact" or $covers.kind == "plain_base_merges"
              or ($covers.kind == "hand_changed_base_merges" and $covers.pipeline_files == []))
       then $f.sign_off else {} end) as $earlier
    | {markers: [$marker],
       context: ($context + (if $rerun == "" then "" elif $marker == "pr_ready" then " \($rerun)." else "; \($rerun)" end)), pr_number: ($f.pr.number | tostring), pr_title: $f.pr.title,
       pr_url: $f.pr.url, base_branch: $f.pr.base, head_sha: $sha, base_deferred: $deferred,
       review_withheld: ($change != null | tostring), withheld_files: ($change.files // [] | tojson),
       earlier_signed_off_sha: ($earlier.commit // ""), earlier_signed_off_run: ($earlier.run_id // ""),
       rereview_since: $since, rereview_scope: $scope,
       linked_issues: ($f.pr.linked_issues | map(tostring) | join(" ")), required_checks: $required,
       conflict_files: $conflicts, sign_off_findings: ($findings | tojson),
       sign_off_review_id: (if $findings == [] then "" else $f.review.id | tostring end)}
      + (if $from != "" then {merged_from: $from} else {} end)' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}
