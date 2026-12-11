#!/usr/bin/env bash
# aggregate-reviews.sh — combine the review swarm's outputs (#3064).
#
# Runs as review-pr's `review-aggregator` step, replacing the aggregator agent:
# every output here is determined by the reviewers' outputs, so no model call.
#
# Env: PRIOR_CONTEXTS — the engine's prior_contexts JSON array. Each entry has
#   step, iteration, context, markers, structured_output (a JSON string or null).
#
# - Reviewer entries are found by convention (#3544): every step named review-* except
#   review-reply-check and review-aggregator, plus validate-workflows. So a reviewer a repo
#   adds in its hook-reviewers workflow counts without editing this script. The `reviewers`
#   table (lib-reviewers.sh) only gives known reviewers a display name and labels; an unknown one gets a
#   name derived from its step name and the `enhancement` label. A reviewer blocks
#   when it has the has_review_issues marker or any critical/warning finding (warnings
#   only under the default `[review] warnings_block`, see below).
#   A reviewer whose output can't be parsed or has no boolean `approved` (the
#   review-findings schema), or that doesn't approve but lists
#   no finding, gets a blocking finding saying so: malformed output is never
#   read as approval.
# - A disputed-only re-review (#3720) runs some reviewers and carries the others from the
#   review being disputed: the last select-reviewers entry's carried_reviewers. Each carried
#   name that no reviewer of this round reports under is added as an approval with no
#   findings (select-reviewers never carries a reviewer that still blocked), so reviewed_by
#   still names every reviewer. Output carried_reviewers (the names actually carried, [] when
#   none) and, when any, carried_from {review_id, head}.
# - review-reply-check (a small agent that runs only when the PR has replies
#   since the last review) lists findings a reply already answered. Those move
#   to answered_findings, except: answers from anyone but a repo owner, member or
#   collaborator or an installed app, and Security and critical findings, which a
#   bot's reply (triage pushback) can't answer: only a person's (a User with that
#   association) can, and the entry then has answered_by_person (#3624;
#   submit-review keeps only those). A reply counts when it is an inline comment on the
#   file or names it by full path or by basename as a whole token (`queries.rs:181`).
# - Every blocking finding of the previous review (fetch-previous-round's previous_blocking,
#   #3587) is accounted for, so the aggregate can't approve while one is neither fixed nor
#   answered, even when no reviewer repeats it. A finding is set aside when a reviewer raised
#   it again this round (same reviewer and file, within 10 lines), when review-reply-check says
#   it was fixed and git shows the file changed since the review that first raised it (#3624) (never on an
#   unchanged head, or when git couldn't tell), or when it was answered (the same trust rules as above). Any other one
#   is carried over as blocking, marked `carried_from` with a "Still open from the previous
#   review" note. A missing or failed reply-check leaves them open. When the previous review's
#   data is unreadable, nothing is carried over.
# - review-reply-check says `unverified` when the file changed but the evidence it got (a cut-off
#   diff, a fix that moved into another file) can't confirm the fix (#3749). Such a finding moves
#   to unverified_findings ("May be fixed in <sha>; not re-raised by <reviewer>.") and doesn't
#   block when all of these hold: git shows the file changed (file_changed == true), the reviewer
#   that raised it ran fresh this round with readable output (a reviewer select-reviewers
#   carried, or one that didn't run, never looked again) and didn't raise it again, and it is
#   neither a Security nor a critical finding. Otherwise it is carried as blocking, worded "not
#   confirmed fixed (<reason>)" instead of "neither fixed nor answered". Unverified findings
#   aren't carried into the next round: only blocking_findings are. A carried message's earlier
#   "Still open from the previous review" prefix is replaced, not stacked.
# - A finding a reviewer tagged with `decision: N` only disputes decision N the user made at
#   the plan gate (#3484). When N is within 1..decision_count of the last fetch-plan-decisions
#   entry, it moves to decided_findings and doesn't block, except Security findings and
#   critical findings, which keep blocking (the tag is model output), as with answered_findings.
#   Without that entry, or with N out of range, it blocks as before. The "did not approve but
#   listed no finding" check still counts it.
# - Blocking on-diff findings that different reviewers raise about one problem merge into
#   one finding (#3482). Two link when they are in the same file and within 10 lines and
#   their suggested fixes name a common code identifier (snake_case, CamelCase or a :: path);
#   findings at the same (file, line) always link. Links chain (single linkage). A group keeps
#   its highest severity, lists the other reviewers in `also_raised_by` and appends their
#   messages. Security leads a group it is in, so its rules still apply. File-less
#   synthetic findings never merge.
# - Off-diff findings are deduplicated by (file, line), keeping the higher
#   severity, and labelled by reviewer (plus `bug` for critical).
# - `[review] warnings_block` (lib-review-delivery.sh's review_setting, default true, #3722):
#   with false, after the merge above, every blocking finding of warning severity moves to
#   nonblocking_warnings, labelled by its reviewer, and doesn't block: the review approves
#   when only warnings remain. A merged group with a critical member is critical and still
#   blocks; a warning several reviewers raised stays a warning. The synthetic findings for a
#   reviewer that returned no parseable output or did not approve but listed no finding always
#   block. With true (or an invalid value), nonblocking_warnings is [] and nothing changes.
#
# Emits the review-aggregator schema fields (reviewed_by, blocking_findings,
# answered_findings, decided_findings, off_diff_findings, nonblocking_warnings, unverified_findings,
# overall_approved, summary) and, since a
# script step can't derive schema markers, the markers themselves: approved,
# has_review_issues, has_blocking_findings, has_warnings.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-reviewers.sh
source "$(lib_path lib-reviewers.sh)"
# shellcheck source=lib-review-delivery.sh
source "$(lib_path lib-review-delivery.sh)"

emit_error() {
  # Fails closed: an aggregation error must not read as approval.
  echo "ERROR: $1" >&2
  jq -cn --arg msg "$1" '{
    markers: ["has_review_issues", "has_blocking_findings", "has_warnings"],
    context: ("Review aggregation failed: " + $msg),
    reviewed_by: "",
    blocking_findings: [{reviewer: "Aggregator", file: "", line: 0, severity: "warning",
      message: ("The review could not be aggregated: " + $msg)}],
    answered_findings: [], decided_findings: [], off_diff_findings: [], nonblocking_warnings: [],
    unverified_findings: [],
    overall_approved: false,
    summary: ("Review aggregation failed: " + $msg)
  }' | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
  exit 1
}

PRIOR_CONTEXTS="${PRIOR_CONTEXTS:-}"
if [ -z "${PRIOR_CONTEXTS}" ] || ! jq -e 'type == "array"' >/dev/null 2>&1 <<< "${PRIOR_CONTEXTS}"; then
  emit_error "PRIOR_CONTEXTS is empty or not a JSON array"
fi

# Whether warning findings block (#3722). An invalid value warns and keeps the default (true).
WARNINGS_BLOCK=$(review_setting warnings_block true)

if ! result=$(jq -c --argjson warnings_block "${WARNINGS_BLOCK}" "$(reviewers_jq)"'
  def sev_rank: if . == "critical" then 2 elif . == "warning" then 1 else 0 end;
  # Code identifiers in a suggestion: tokens with _, :: or a camelCase boundary, plus the last
  # segment of a :: path. English words are dropped.
  def code_symbols:
    [ scan("[A-Za-z_][A-Za-z0-9_]*(?:::[A-Za-z_][A-Za-z0-9_]*)*")
      | select(length >= 4 and test("_|::|[a-z][A-Z]")) ] as $t
    | ($t + [ $t[] | select(contains("::")) | split("::") | last ])
    | map(select(length >= 4)) | unique;
  def merge_window: 10;
  def linked($a; $b):
    $a.file == $b.file and $a.file != ""
    and ($a.line == $b.line
         or ($a.reviewer != $b.reviewer
             and (($a.line - $b.line) | if . < 0 then -. else . end) <= merge_window
             and ((($a._symbols // []) - (($a._symbols // []) - ($b._symbols // []))) | length) > 0));
  # Single-linkage groups of findings, each emitted as one finding.
  def merge_findings:
    [ to_entries[] | .value + {_i: .key} ] as $items
    | reduce $items[] as $x ([]; . as $groups
        | ([ $groups[] | select(any(.[]; linked(.; $x))) ] | add // []) as $joined
        | [ $groups[] | select(any(.[]; linked(.; $x)) | not) ] + [ $joined + [$x] ])
    | map(sort_by(._i)) | sort_by(.[0]._i)
    | map(. as $g
        | ($g | sort_by([(.reviewer != "Security"), -(.severity | sev_rank), ._i]) | first) as $p
        | [ $g[] | select(._i != $p._i) ] as $others
        | ([ $others[].reviewer ] | unique | map(select(. != $p.reviewer))) as $also
        | $p
          + {severity: (if any($g[]; .severity == "critical") then "critical" else "warning" end),
             message: ($p.message + ([ $others[] | " Also raised by \(.reviewer) at \(.file):\(.line): \(.message)" ] | join("")))}
          + (if ($also | length) > 0 then {also_raised_by: $also} else {} end)
        | del(._i, ._symbols));
  # structured_output first, then the context string, as JSON objects.
  def json_obj: strings | try fromjson catch empty | objects;
  def parsed:
    ((.structured_output // empty) | json_obj)
    // ((.context // empty) | json_obj)
    // null;
  # A reviewer output counts only with a boolean `approved` (review-findings
  # schema); anything else is unreadable and blocks.
  def review_out:
    ([ ((.structured_output // empty) | json_obj), ((.context // empty) | json_obj) ]
     | map(select((.approved | type) == "boolean")) | first) // null;

  . as $all
  # Number of decisions fetch-plan-decisions listed (the last entry wins; 0 when absent).
  | ([ $all[] | select(.step == "fetch-plan-decisions") ] | last // null
     | if . == null then 0 else ((parsed // {}) | .decision_count // 0 | tonumber? // 0) end) as $decision_count
  | [ $all[] | select((.step | type) == "string" and (.step | is_reviewer_step)) ]
    # A retried or repeated reviewer: keep its last entry.
    | group_by(.step) | map(last) as $entries
  | [ $entries[] | . as $e | ($e.step | reviewer_info) as $r | ($e | review_out) as $out
      | {
          step: $e.step, name: $r.name, labels: $r.labels, out: $out,
          marker_blocks: (($e.markers // []) | index("has_review_issues") != null)
        } ] as $fresh
  # Reviewers carried from the disputed review (select-reviewers, #3720): approvals with no
  # findings, added only when no reviewer of that name ran this round (a fresh result wins).
  | ([ $all[] | select(.step == "select-reviewers") ] | last // null
     | if . == null then {} else (parsed // {}) end) as $sel
  | [ ($sel.carried_reviewers // [])[]? | strings | select(. != "") ] as $carried_names
  | [ $carried_names | unique[] as $n
      | select(any($fresh[]; .name == $n) | not)
      | ($n | reviewer_step) as $st
      | select($st != "")
      | {step: $st, name: $n, labels: ($st | reviewer_info).labels,
         out: {approved: true, findings: [], off_diff_findings: []},
         marker_blocks: false, carried: true} ] as $carried
  | ($fresh + $carried) as $revs

  # Findings that block, per reviewer.
  | [ $revs[] | . as $v
      | if $v.out == null then
          [{reviewer: $v.name, file: "", line: 0, severity: "warning", _always_block: true,
            message: ("The " + $v.name + " reviewer returned no parseable output, so its review could not be read. Re-run the review.")}]
        else
          ( [ ($v.out.findings // [])[]? | objects
              | select((.severity // "") | IN("critical", "warning"))
              | {reviewer: $v.name, file: ((.file // "") | tostring), line: ((.line // 0) | tonumber? // 0),
                 severity: .severity,
                 decision: (.decision | if type == "number" and . == floor and . >= 1 then . else null end),
                 _symbols: ((.suggestion // "") | tostring | code_symbols),
                 message: ((.message // "") + (if (.suggestion // "") != "" then " Suggested fix: " + .suggestion else "" end))} ] ) as $f
          | if ($f | length) == 0 and ($v.marker_blocks or ($v.out.approved == false)) then
              [{reviewer: $v.name, file: "", line: 0, severity: "warning", _always_block: true,
                message: ("The " + $v.name + " reviewer did not approve but listed no finding: " + (($v.out.summary // "") | tostring))}]
            else $f end
        end
    ] | add // [] | . as $reviewer_findings
  # Findings that only dispute an in-range decision do not block (#3484). The tag is model
  # output, so it never sets aside a Security or critical finding, as with answered findings.
  | [ $reviewer_findings[] | . + {decidable: (.decision != null and .decision <= $decision_count
                                              and .reviewer != "Security" and .severity != "critical")} ] as $tagged
  | [ $tagged[] | select(.decidable) | del(.decidable, ._symbols) ] as $decided
  | [ $tagged[] | select(.decidable | not) | del(.decidable, .decision) ] as $blocking_all

  # Replies that answered a finding (review-reply-check), matched by reviewer, file and line.
  | ([ $all[] | select(.step == "review-reply-check") ] | last // null | if . == null then [] else (parsed // {} | .answered // []) end) as $answers
  # Only a reply from someone with write access to the repo (owner, member,
  # collaborator) or from an app installed on it (a Bot, such as the pipeline
  # posting triage pushback) can set a finding aside; anyone can comment on a
  # public PR. The answered_by from the agent is not trusted on its own: it reads
  # untrusted reply text too, so an injected comment could make it name a
  # trusted author. A finding is set aside only when that trusted author
  # actually posted a reply about the file of the finding: an inline comment on
  # it, or a reply whose body names it (triage pushback includes <file>:<line>).
  | ([ $all[] | select(.step == "fetch-pr-replies") ] | last // null
     | if . == null then [] else ((parsed // {}) | .replies // []) end
     | [ .[]? | objects
         | select(((.author_association // "") | IN("OWNER", "MEMBER", "COLLABORATOR")) or .author_type == "Bot")
         | {author: ((.author // "") | tostring), author_type: ((.author_type // "") | tostring),
            association: ((.author_association // "") | tostring), path: ((.path // "") | tostring), body: ((.body // "") | tostring)} ]) as $trusted_replies
  # A reply from a trusted author, about the file, backs an agent claim that it answered.
  | def basename_re($file):
      ($file | split("/") | last | gsub("(?<c>[.^$*+?()\\[\\]{}|\\\\-])"; "\\\(.c)"))
      | "(^|[^A-Za-z0-9_./-])" + . + "($|[^A-Za-z0-9_])";
    def names_file($r; $file):
      $r.path == $file or ($r.body | contains($file)) or ($r.body | test(basename_re($file)));
    def trusted_answer($who; $file):
      $who != "" and $file != ""
      and any($trusted_replies[]; .author == $who and names_file(.; $file));
    # A person (not an app) with write access: the only author whose reply can answer a
    # Security or critical finding (#3624).
    def person_answer($who; $file):
      $who != "" and $file != ""
      and any($trusted_replies[]; .author == $who and .author_type != "Bot" and names_file(.; $file));
    def can_answer($who; $file; $sev; $reviewer):
      if $reviewer == "Security" or $sev == "critical" then person_answer($who; $file)
      else trusted_answer($who; $file) end;
    # review-reply-check names the reviewer by step name; accept the display name too. The
    # reverse lookup works even when the reviewer did not run this round.
    def same_reviewer($x; $display):
      $x == $display or (($x | startswith("review-")) and (($x | reviewer_info).name) == $display);
  [ $blocking_all[] | . as $b
      | ([ $revs[] | select(.name == $b.reviewer) | .step ] | first // "") as $b_step
      | ([ $answers[]? | objects
           | select(((.reviewer // "") | IN($b.reviewer, $b_step)) and ((.file // "") | tostring) == $b.file
                    and (((.line // 0) | tonumber? // 0)) == $b.line) ] | first) as $a
      | if $a != null and can_answer((($a.answered_by // "") | tostring); $b.file; $b.severity; $b.reviewer)
        then $b + {answered: true, answered_by: (($a.answered_by // "") | tostring), reply: (($a.reply // "") | tostring),
                   answered_by_person: person_answer((($a.answered_by // "") | tostring); $b.file)}
        else $b + {answered: false} end
    ] as $marked

  # Blocking findings of the previous review that no reviewer repeated, unless fixed or answered (#3587).
  # fetch-previous-round supplies them (nothing is carried when its data was unreadable);
  # review-reply-check judges fixed/answered. "Fixed" also needs git to show the file changed
  # since that review commit (file_changed == true), so on an unchanged head, or when git
  # could not tell (null or missing), every unanswered finding stays open.
  | ([ $all[] | select(.step == "fetch-previous-round") ] | last // null | if . == null then {} else (parsed // {}) end) as $pf
  | (if ($pf.previous_available // "") == "true" and (($pf.previous_blocking // null) | type) == "array"
     then [ $pf.previous_blocking[] | objects | select(((.file // "") | tostring) != "") ] else [] end) as $prev
  | (($pf.previous_head // "") | tostring | .[0:8]) as $prev_sha
  | ([ $all[] | select(.step == "review-reply-check") ] | last // null
     | if . == null then [] else ((parsed // {}) | .previous // []) end) as $prev_status
  | [ $prev[] | . as $p
      | {reviewer: ((.reviewer // "") | tostring), file: (.file | tostring), line: ((.line // 0) | tonumber? // 0),
         severity: (if (.severity // "") == "critical" then "critical" else "warning" end),
         message: ((.message // "") | tostring)} as $f
      | ([ $prev_status[]? | objects
           | select(same_reviewer((.reviewer // "") | tostring; $f.reviewer)
                    and ((.file // "") | tostring) == $f.file
                    and (((.line // 0) | tonumber? // 0)) == $f.line) ] | first) as $s
      | ([ $answers[]? | objects
           | select(same_reviewer((.reviewer // "") | tostring; $f.reviewer)
                    and ((.file // "") | tostring) == $f.file
                    and (((.line // 0) | tonumber? // 0)) == $f.line) ] | first) as $ans
      | (($s.answered_by // $ans.answered_by // "") | tostring) as $who
      | ((($s.status // "") == "answered") or ($ans != null)) as $says_answered
      | (if any($reviewer_findings[]; .reviewer == $f.reviewer and .file == $f.file
                and ((.line - $f.line) | if . < 0 then -. else . end) <= merge_window) then "covered"
         elif ($s.status // "") == "fixed" and $p.file_changed == true then "fixed"
         elif $says_answered and can_answer($who; $f.file; $f.severity; $f.reviewer) then "answered"
         # Unverified (#3749): set aside only when the file changed and the raising reviewer looked
         # again this round and stayed silent; never for Security or critical findings.
         elif ($s.status // "") == "unverified" then
           (if $p.file_changed == true and $f.reviewer != "Security" and $f.severity != "critical"
               and any($fresh[]; .name == $f.reviewer and .out != null)
            then "unverified" else "unconfirmed" end)
         else "open" end) as $state
      | $f + {state: $state,
              carried_from: (($p.carried_from // "") | tostring | if . == "" then $prev_sha else . end),
              answered_by: $who, reply: (($s.reply // $ans.reply // "") | tostring),
              answered_by_person: person_answer($who; $f.file),
              reason: (($s.reason // "") | tostring), last_change: (($p.last_change // "") | tostring)}
    ] as $prev_classified
  # The earlier prefix of a carried message is replaced, so rounds do not stack them. The reason is
  # model output about PR content: display text only, on one line, capped, without parentheses
  # (so the prefix stays strippable).
  | def strip_carry:
      sub("^Still open from the previous review \\([^)]*\\): (neither fixed nor answered|not confirmed fixed( \\([^()]*\\))?)\\. "; "");
    def one_line_reason:
      gsub("\\s+"; " ") | gsub("\\("; "[") | gsub("\\)"; "]") | sub("^ +"; "") | sub(" +$"; "")
      | if length > 200 then .[0:200] + "…" else . end;
  [ $prev_classified[] | select(.state == "open" or .state == "unconfirmed")
      | . as $c
      | ($c.reason | one_line_reason) as $why
      | del(.state, .answered_by, .reply, .answered_by_person, .reason, .last_change)
      | . + {message: ("Still open from the previous review (\(.carried_from)): "
                       + (if $c.state == "open" then "neither fixed nor answered"
                          else "not confirmed fixed" + (if $why != "" then " (\($why))" else "" end) end)
                       + ". " + (.message | strip_carry))} ] as $open
  | [ $prev_classified[] | select(.state == "answered") | del(.state, .reason, .last_change) ] as $prev_answered
  | [ $prev_classified[] | select(.state == "unverified")
      | {reviewer, file, line, severity, carried_from, reason: (.reason | one_line_reason)}
        + (if .last_change != "" then {last_change} else {} end)
        + {message: ("May be fixed in \(if .last_change != "" then .last_change else .carried_from end); not re-raised by \(.reviewer). "
                     + (.message | strip_carry))} ] as $unverified
  | ([ $marked[] | select(.answered | not) | del(.answered) ] + $open | merge_findings) as $blocking_merged
  # [review] warnings_block = false (#3722): warnings stop blocking, after the merge, so a group
  # with a critical member is critical and blocks. Synthetic findings (_always_block) still block.
  | (if $warnings_block then $blocking_merged
     else [ $blocking_merged[] | select(.severity == "critical" or ._always_block == true) ] end
     | map(del(._always_block))) as $blocking
  | (if $warnings_block then []
     else [ $blocking_merged[] | select(.severity != "critical" and ._always_block != true)
            | del(._always_block) | . as $w
            | . + {labels: (([ $revs[] | select(.name == $w.reviewer) | .labels ] | first) // ["enhancement"])} ]
     end) as $nonblocking
  | ([ $marked[] | select(.answered) | del(.answered, ._symbols, ._always_block) ] + $prev_answered) as $answered
  | ([ $prev_classified[] | select(.state == "fixed" or .state == "answered") ] | length) as $prev_settled

  # Off-diff findings: dedupe by (file, line), keep the higher severity.
  | [ $revs[] | . as $v | ($v.out.off_diff_findings // [])[]? | objects
      | {file: ((.file // "") | tostring), line: ((.line // 0) | tonumber? // 0),
         severity: (if (.severity // "") == "critical" then "critical" else "warning" end),
         title: ((.title // "") | tostring), message: ((.body // .message // "") | tostring),
         reviewer: $v.name,
         labels: ($v.labels + (if .severity == "critical" then ["bug"] else [] end) | unique)} ]
    | group_by([.file, .line]) | map(max_by(.severity | sev_rank)) as $off_diff

  | ($blocking | length == 0) as $approved
  | {
      markers: (
        (if $approved then ["approved"] else ["has_review_issues"] end)
        + (if ($blocking | length) > 0 then ["has_blocking_findings"] else [] end)
        + (if any($blocking[]; .severity == "warning") then ["has_warnings"] else [] end)),
      reviewed_by: ([ $revs[].name ] | join(", ")),
      carried_reviewers: [ $carried[].name ],
      blocking_findings: $blocking,
      answered_findings: $answered,
      decided_findings: $decided,
      off_diff_findings: $off_diff,
      nonblocking_warnings: $nonblocking,
      unverified_findings: $unverified,
      overall_approved: $approved,
      summary: ((
        if ($revs | length) == 0 then "No reviewer output found."
        elif $approved then
          (if ($nonblocking | length) > 0
           then "No blocking findings; \($nonblocking | length) warning(s) listed as not blocking ([review] warnings_block = false)."
           else "All reviewers approved." end)
          + (if ($answered | length) > 0 then " \($answered | length) finding(s) were already answered on the PR." else "" end)
          + (if ($decided | length) > 0 then " \($decided | length) finding(s) dispute a decision the user made; not blocking." else "" end)
          + (if $prev_settled > 0 then " \($prev_settled) finding(s) from the previous review were fixed or answered." else "" end)
          + (if ($unverified | length) > 0 then " \($unverified | length) finding(s) from the previous review may be fixed (not re-raised, not confirmed)." else "" end)
        else "\($blocking | length) blocking finding(s) from \([ $blocking[] | .reviewer, (.also_raised_by // [])[] ] | unique | join(", "))."
          + (if ($answered | length) > 0 then " \($answered | length) already answered." else "" end)
          + (if ($decided | length) > 0 then " \($decided | length) finding(s) dispute a decision the user made; not blocking." else "" end)
          + (if ($open | length) > 0 then " \($open | length) finding(s) from the previous review are still open." else "" end)
          + (if ($nonblocking | length) > 0 then " \($nonblocking | length) warning(s) not blocking." else "" end)
          + (if ($unverified | length) > 0 then " \($unverified | length) finding(s) from the previous review may be fixed (not re-raised, not confirmed)." else "" end)
        end)
        + (if ($carried | length) > 0
           then " \($carried | length) reviewer(s) carried from the previous review (\(($sel.carried_head // "") | tostring | .[0:8]))."
           else "" end))
    }
  + (if ($carried | length) > 0
     then {carried_from: {review_id: (($sel.carried_review_id // "") | tostring),
                          head: (($sel.carried_head // "") | tostring)}}
     else {} end)
  | .context = .summary
' <<< "${PRIOR_CONTEXTS}"); then
  emit_error "jq failed to aggregate the reviewer outputs"
fi

# No reviewer ran at all (every entry missing): never approve an empty review.
if [ "$(jq '[.reviewed_by] | .[0] == ""' <<< "${result}")" = "true" ]; then
  emit_error "no reviewer output was found in prior_contexts"
fi

printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "${result}"
