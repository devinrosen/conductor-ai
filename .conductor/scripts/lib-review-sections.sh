#!/usr/bin/env bash
# lib-review-sections.sh — some of a review body's sections, in bash (#3665).
#
# The base no longer calls it: `conductor pipeline review-body` (#4729) builds the whole body. It
# stays for a repo's own submit-review.sh that loads it. Such a script should call the command
# instead (pipeline/README.md, "Review delivery").
#
# Source this file: source "$(lib_path lib-review-sections.sh)"
# Ported from a downstream iOS repo's override (ios-app#452, #519, #581, #640, #641), so a repo
# no longer overrides submit-review.sh for them. Pure functions apart from git reads;
# test-review-sections.sh calls them directly. Bash 3.2 compatible.
#
# review_heading APPROVED INCOMPLETE SKIPPED TOTAL
#   The review heading. Blocking findings outrank a missing reviewer: the PR needs changes
#   either way. With none, a reviewer that should have run and didn't makes the review
#   "Incomplete". Reviewers skipped because the diff didn't need them leave it partial, and
#   the heading says so: an All Clear from two of six reviewers must not read like one from
#   all six. When a review has no data payload, check-pr-ready.sh reads the verdict from the
#   body's first line and accepts only the two All Clear forms below (#3835), so the heading
#   must stay the first line and keep these exact forms.
#
# review_scope_line SCOPE SINCE COMMITS FILES [LIMITED]
#   The "**Scope:**" line: the full PR or the commits since the last review, with the commit
#   and file counts when known (COMMITS / FILES empty or not a number: left out). Prints
#   nothing for an unknown or empty SCOPE. A non-empty LIMITED
#   on an incremental scope is the re-review after a base conflict, limited to the PR's files
#   (#4211): the line reads "the base merge and its resolution since `sha` (N files)", without
#   the commit count, which would count the base's commits.
#
# review_skipped_reviewers REVIEWED_BY HAS_CODE HAS_SECURITY HAS_WORKFLOW DETECT_CONTEXT
#   Compares the base reviewer roster with who reported (REVIEWED_BY, the aggregator's
#   comma-separated names). Each HAS_* is "true", "false" or "unknown" (the detector failed).
#   Sets REVIEW_SKIPPED_SECTION (markdown list, empty when nobody was skipped),
#   REVIEW_SKIPPED_COUNT, REVIEW_REVIEWER_TOTAL and REVIEW_INCOMPLETE ("true" when a gated
#   reviewer is missing although its condition holds or couldn't be checked). The roster:
#   Architecture and DRY Abstraction always run; Security runs on has_security_changes;
#   Performance, Error Handling and Test Coverage on has_code_changes. Workflow Semantics
#   (has_workflow_changes) only counts toward Incomplete: it isn't in the total, so a PR
#   without workflow changes doesn't read as partial. Reviewers a repo's hooks add aren't on
#   the roster.
#
# pr_changed_lines_json BASE_REF
#   The new-side line ranges the PR adds or changes, from `git diff BASE_REF...HEAD`, as
#   {"<path>": [[first, last], ...]}. Pure deletions add no range. A failed git diff prints
#   nothing on stdout, leaves git's error on stderr and returns 1.
#
# split_off_diff_findings PRIOR_OUTPUT CHANGED_LINES
#   PRIOR_OUTPUT with each off-diff finding that sits on a line the PR added or changed taken
#   out of .off_diff_findings: into .off_diff_duplicates when a blocking finding covers it
#   (same file, and the same line or the same reviewer), else into .in_pr_off_diff_findings,
#   which the review lists as notes instead of filing issues. An incremental re-review sees
#   only the commits since the last review, so code an earlier commit of the PR added looks
#   unchanged to it (ios-app#640).
#
# finding_line_change PREV FILE LINE
#   Which commit since PREV changed or removed FILE:LINE (the line as it stood in PREV).
#   Prints the short hash, or nothing when HEAD still has the line unchanged. Returns 1 when
#   the line can't be traced.
#
# since_review_entry FINDING PRIOR_OUTPUT PREV_HEAD
#   One "Since the last review" line for a blocking finding of the previous review
#   (fetch-previous-round's previous_blocking entry), from this round's aggregate:
#     Still open  still blocking: a reviewer raised it again (same reviewer and file, within
#                 10 lines, as the aggregator matches) or it was carried over
#     Answered    in answered_findings (the aggregator applied the trusted-author rules)
#     Decided     in decided_findings: it disputes a decision made at the plan gate
#     Still open, not blocking
#                 in nonblocking_warnings (same match as Still open): a warning that no longer
#                 blocks under `[review] warnings_block = false` (#3722)
#     Possibly fixed, not re-raised
#                 in unverified_findings: review-reply-check couldn't confirm the fix and the
#                 reviewer that raised it didn't raise it again (#3749); with in_other_file,
#                 its own file didn't change and the fix would be in another one (#3783)
#     Fixed       in fixed_elsewhere_findings: fixed in another file, with the reply check's
#                 reason (#3783), or a commit since the review changed the finding's own line
#     Accepted    in accepted_sign_offs: a removed or flipped test a person accepted (#4312); or in
#                 accepted_findings: any other finding a person accepted (#4520), at its exact
#                 place with the same message, checked before Still open
#     Resolved    in resolved_findings: the reviewer that raised it ruled it resolved, with its
#                 reason (#4689). Checked first, by its exact place: an open finding of the same
#                 reviewer nearby is another one
#     Resolved    no longer reported; says whether a commit changed other lines of the file,
#                 none touched it, or the lookup failed

# Reviewer names compared as lower-case letters only ("Error Handling" == "error-handling").
# shellcheck disable=SC2016  # jq source, not shell
_REVIEW_KEY_JQ='def reviewer_key: (. // "") | tostring | ascii_downcase | gsub("[^a-z]"; "");'

review_heading() {
  local approved="$1" incomplete="$2" skipped="$3" total="$4"
  [[ "${skipped}" =~ ^[0-9]+$ ]] || skipped=0
  if [ "${approved}" != "true" ]; then
    echo "## Conductor Review Swarm — Changes Requested"
  elif [ "${incomplete}" = "true" ]; then
    echo "## Conductor Review Swarm — Incomplete"
  elif [ "${skipped}" -gt 0 ]; then
    echo "## Conductor Review Swarm — All Clear (partial: ${skipped} of ${total} reviewers skipped)"
  else
    echo "## Conductor Review Swarm — All Clear"
  fi
}

# _count_noun N NOUN — "1 file", "3 files".
_count_noun() {
  if [ "$1" = "1" ]; then echo "1 $2"; else echo "$1 $2s"; fi
}

review_scope_line() {
  local scope="$1" since="$2" commits="$3" files="$4" limited="${5:-}" parts=""
  [[ "${commits}" =~ ^[0-9]+$ ]] || commits=""
  [[ "${files}" =~ ^[0-9]+$ ]] || files=""
  case "${scope}" in
    full)
      if [ -n "${files}" ]; then
        echo "**Scope:** the full PR ($(_count_noun "${files}" file))"
      else
        echo "**Scope:** the full PR"
      fi
      ;;
    incremental)
      if [ -n "${limited}" ]; then
        if [ -n "${files}" ]; then
          parts="${files} PR $(_count_noun "${files}" file | cut -d' ' -f2)"
        fi
        if [ -n "${since}" ]; then
          echo "**Scope:** the base merge and its resolution since \`${since:0:7}\`${parts:+ (${parts})}"
        else
          echo "**Scope:** the base merge and its resolution${parts:+ (${parts})}"
        fi
        return 0
      fi
      [ -n "${since}" ] && parts="\`${since:0:7}\`"
      if [ -n "${files}" ]; then
        parts="${parts:+${parts}, }$(_count_noun "${files}" file)"
      fi
      if [ -n "${since}" ] && [ -n "${commits}" ]; then
        echo "**Scope:** $(_count_noun "${commits}" commit) since the last review (${parts})"
      else
        echo "**Scope:** the commits since the last review${parts:+ (${parts})}"
      fi
      ;;
  esac
}

review_skipped_reviewers() {
  local reviewed_by="$1" has_code="$2" has_security="$3" has_workflow="$4" context="$5"
  local key entry name gate cond desc
  key=$(printf '%s' "${reviewed_by}" | tr '[:upper:]' '[:lower:]' | tr -cd 'a-z')
  REVIEW_SKIPPED_SECTION=""
  REVIEW_SKIPPED_COUNT=0
  REVIEW_REVIEWER_TOTAL=6
  REVIEW_INCOMPLETE="false"
  local no_change_skip="false"
  # name:key:gate — the marker each conditional reviewer runs on.
  for entry in "Security:security:security" "Performance:performance:code" \
      "Error Handling:errorhandling:code" "Test Coverage:testcoverage:code" \
      "Workflow Semantics:workflowsemantics:workflow"; do
    name="${entry%%:*}"
    gate="${entry##*:}"
    entry="${entry#*:}"
    case "${key}" in *"${entry%%:*}"*) continue ;; esac
    case "${gate}" in
      security) cond="${has_security}"; desc="code or CI changes" ;;
      code) cond="${has_code}"; desc="code changes" ;;
      *) cond="${has_workflow}"; desc="workflow changes" ;;
    esac
    case "${cond}" in
      true)
        REVIEW_INCOMPLETE="true"
        REVIEW_SKIPPED_SECTION="${REVIEW_SKIPPED_SECTION}- **${name}** — did not report although the diff has ${desc}
"
        ;;
      false)
        # A Workflow Semantics skip is the normal case; it isn't listed.
        [ "${gate}" = "workflow" ] && continue
        no_change_skip="true"
        REVIEW_SKIPPED_SECTION="${REVIEW_SKIPPED_SECTION}- **${name}** — skipped: the diff has no ${desc}
"
        ;;
      *)
        REVIEW_INCOMPLETE="true"
        REVIEW_SKIPPED_SECTION="${REVIEW_SKIPPED_SECTION}- **${name}** — did not report, and the diff could not be checked for ${desc}
"
        ;;
    esac
    [ "${gate}" = "workflow" ] || REVIEW_SKIPPED_COUNT=$(( REVIEW_SKIPPED_COUNT + 1 ))
  done
  # Name the files that decided a no-change skip, so a reader can tell whether the
  # classifier was right.
  if [ "${no_change_skip}" = "true" ] && [ -n "${context}" ]; then
    REVIEW_SKIPPED_SECTION="${REVIEW_SKIPPED_SECTION}
Decided by \`detect-file-types.sh\`: ${context}
"
  fi
}

pr_changed_lines_json() {
  local base_ref="$1" diff
  diff=$(git diff --no-color --no-ext-diff -U0 "${base_ref}...HEAD") || return 1
  printf '%s\n' "${diff}" | awk '
    /^\+\+\+ / {
      path = substr($0, 5)
      if (path == "/dev/null") { path = "" } else { sub(/^b\//, "", path) }
      next
    }
    /^@@ / && path != "" {
      # @@ -a[,b] +c[,d] @@ : d omitted means 1, d == 0 means no new lines
      split($3, plus, ",")
      start = substr(plus[1], 2) + 0
      count = (2 in plus) ? plus[2] + 0 : 1
      if (count > 0) print path "\t" start "\t" (start + count - 1)
    }
  ' | jq -R -s '
    split("\n") | map(select(length > 0) | split("\t"))
    | reduce .[] as $r ({}; .[$r[0]] += [[($r[1] | tonumber), ($r[2] | tonumber)]])
  '
}

split_off_diff_findings() {
  echo "$1" | jq --argjson changed "$2" '
    def line_no: (.line | tostring | tonumber? // null);
    def in_pr:
      line_no as $l
      | $l != null and any(($changed[.file // ""] // [])[]; .[0] <= $l and $l <= .[1]);
    (.blocking_findings // []) as $blocking
    | def duplicate:
        . as $o
        | any($blocking[]; .file == $o.file
            and ((.line | tostring) == ($o.line | tostring) or .reviewer == $o.reviewer));
    (.off_diff_findings // []) as $all
    | .off_diff_findings = [$all[] | select(in_pr | not)]
    | .off_diff_duplicates = [$all[] | select(in_pr and duplicate)]
    | .in_pr_off_diff_findings = [$all[] | select(in_pr and (duplicate | not))]
  '
}

# `git blame --reverse` follows the line forward from PREV and names the last commit that
# still had it; the commit after that one changed it. `git log -L` would read the line
# number against HEAD, which names the wrong line once an earlier part of the file moved.
finding_line_change() {
  local prev="$1" file="$2" line="$3" last_seen head next
  [[ "${line}" =~ ^[0-9]+$ ]] || return 1
  last_seen=$(git blame --reverse --porcelain -L "${line},${line}" "${prev}..HEAD" -- "${file}" 2>/dev/null \
    | sed -n 1p | cut -d ' ' -f 1) || return 1
  [ -n "${last_seen}" ] || return 1
  head=$(git rev-parse HEAD) || return 1
  [ "${last_seen}" = "${head}" ] && return 0
  next=$(git rev-list --reverse --ancestry-path "${last_seen}..HEAD" | sed -n 1p)
  [ -n "${next}" ] || return 1
  git rev-parse --short "${next}"
}

since_review_entry() {
  local finding="$1" prior="$2" prev="$3"
  local f_file f_line f_reviewer f_label state carried fix_commit file_commit
  f_file=$(echo "${finding}" | jq -r '.file // ""')
  f_line=$(echo "${finding}" | jq -r '.line // 0')
  f_reviewer=$(echo "${finding}" | jq -r '.reviewer // ""')
  f_label="\`${f_file}:${f_line}\` (${f_reviewer})"

  # The aggregate's own verdict on the finding, first match wins.
  if ! state=$(echo "${prior}" | jq -r --argjson f "${finding}" "${_REVIEW_KEY_JQ}"'
    def num: tonumber? // 0;
    def same_reviewer($x): ($f.reviewer | reviewer_key) as $k
      | any(([$x.reviewer] + ($x.also_raised_by // []))[]; reviewer_key == $k);
    def near($x): (($x.line | num) - ($f.line | num)) | (if . < 0 then -. else . end) <= 10;
    def exact($x): ($x.file // "") == $f.file and (($x.line | num) == ($f.line | num))
      and (($x.reviewer | reviewer_key) == ($f.reviewer | reviewer_key));
    ([(.resolved_findings // [])[] | select(exact(.))] | first) as $r
    | ([(.accepted_findings // [])[] | select(exact(.) and ((.message // "") as $m | ($f.message // "") | endswith($m)))]
        | first) as $h
    | if $r != null then "ruled\t\(($r.reason // "") | tostring | gsub("\\s+"; " "))"
    elif $h != null then "accepted\t\(($h.accepted_by // "") | tostring) at \(($h.accepted_commit // "") | tostring)"
    elif any((.blocking_findings // [])[]; (.file // "") == $f.file and same_reviewer(.) and near(.))
      then "open"
    elif any((.nonblocking_warnings // [])[]; (.file // "") == $f.file and same_reviewer(.) and near(.))
      then "warning"
    else ([(.answered_findings // [])[] | select(exact(.))] | first) as $a
      | ([(.decided_findings // [])[] | select(exact(.))] | first) as $d
      | ([(.unverified_findings // [])[] | select(exact(.))] | first) as $u
      | ([(.fixed_elsewhere_findings // [])[] | select(exact(.))] | first) as $e
      | ([(.accepted_sign_offs // [])[] | select((.file // "") == $f.file and same_reviewer(.) and near(.))] | first) as $s
      | if $f.sign_off == true and $s != null
          then "accepted\t\(($s.accepted_by // "") | tostring) at \(($s.accepted_commit // "") | tostring)"
        elif $e != null then "elsewhere\t\(($e.reason // "") | tostring | gsub("\\s+"; " "))"
        elif $a != null then "answered\t\(($a.answered_by // "") | tostring)"
        elif $d != null then "decided\t\(($d.decision // "") | tostring)"
        elif $u != null and $u.in_other_file == true
          then "maybe-elsewhere\t\(($u.carried_from // "") | tostring)"
        elif $u != null then "unverified\t\(($u.last_change // $u.carried_from // "") | tostring)"
        else "" end
    end'); then
    # A failed lookup is not "no longer reported": say so instead of falling through to Resolved.
    echo "Warning: could not classify ${f_label}: the state lookup failed" >&2
    echo "- **Unknown:** ${f_label} (could not determine its state)"
    return 0
  fi
  case "${state}" in
    ruled*)
      local ruling="${state#ruled}"
      ruling="${ruling#$'\t'}"
      echo "- **Resolved:** ${f_label} — the reviewer${ruling:+: }${ruling:- says so}"
      return 0 ;;
    open)
      echo "- **Still open:** ${f_label}"
      return 0 ;;
    warning)
      echo "- **Still open, not blocking (warning):** ${f_label}"
      return 0 ;;
    elsewhere*)
      local why="${state#elsewhere}"
      why="${why#$'\t'}"
      echo "- **Fixed:** ${f_label} — in another file${why:+: ${why}}"
      return 0 ;;
    maybe-elsewhere*)
      local from="${state#maybe-elsewhere}"
      from="${from#$'\t'}"
      echo "- **Possibly fixed, not re-raised:** ${f_label} — may be fixed in another file${from:+ since ${from}}"
      return 0 ;;
    accepted*)
      local accepted="${state#accepted}"
      echo "- **Accepted by a person:** ${f_label} — by ${accepted#$'\t'}"
      return 0 ;;
    answered*)
      local who="${state#answered}"
      who="${who#$'\t'}"
      echo "- **Answered:** ${f_label}${who:+ — by ${who}}"
      return 0 ;;
    decided*)
      local decision="${state#decided}"
      decision="${decision#$'\t'}"
      echo "- **Decided at the plan gate:** ${f_label}${decision:+ — decision ${decision}}"
      return 0 ;;
    unverified*)
      local sha="${state#unverified}"
      sha="${sha#$'\t'}"
      echo "- **Possibly fixed, not re-raised:** ${f_label}${sha:+ — may be fixed in ${sha}}"
      return 0 ;;
  esac

  # The review that first raised a carried-over finding is where its line number holds.
  carried=$(echo "${finding}" | jq -r '.carried_from // ""')
  if [ -n "${carried}" ] && git cat-file -e "${carried}^{commit}" 2>/dev/null; then
    prev="${carried}"
  fi
  if [ -z "${prev}" ] || ! git cat-file -e "${prev}^{commit}" 2>/dev/null; then
    # A missing commit (force-push, rebase) is a failed lookup, not "nothing changed".
    echo "Warning: could not look up the fixing commit for ${f_label}: ${prev:-<none>} is not in this branch's history" >&2
    echo "- **Resolved:** ${f_label} — no longer reported (could not look up the fixing commit)"
    return 0
  fi

  if fix_commit=$(finding_line_change "${prev}" "${f_file}" "${f_line}"); then
    if [ -n "${fix_commit}" ]; then
      echo "- **Fixed:** ${f_label} — in ${fix_commit}"
      return 0
    fi
  else
    echo "Warning: could not trace ${f_label} from ${prev}; checking the file's history instead" >&2
  fi

  if ! file_commit=$(git log -1 --format=%h "${prev}..HEAD" -- "${f_file}" 2>/dev/null); then
    echo "Warning: could not look up the fixing commit for ${f_label}: git log failed" >&2
    echo "- **Resolved:** ${f_label} — no longer reported (could not look up the fixing commit)"
  elif [ -n "${file_commit}" ]; then
    echo "- **Resolved:** ${f_label} — no longer reported; ${file_commit} changed the file, not that line"
  else
    echo "- **Resolved:** ${f_label} — no longer reported, and no commit since the last review touched that file"
  fi
}
