#!/usr/bin/env bash
# The review-pipeline file list (REVIEW_PIPELINE_RE in lib-review-pipeline.sh) covers every file
# review-pr uses (#4082). The walk starts from review-pr.wf and every listed script that exists,
# and follows what each one names:
#   a workflow: `run = ".conductor/scripts/N"` (a script), `call workflow N` (a hook, reported
#               even when no layer has it, walked when this tree does), any other `call N` (an
#               agent), the `with = [...]` prompts and the `output = "S"` schemas;
#   a script:   `lib_path N` (in `source "$(lib_path N)"` and `lib_run "$(lib_path N)"`), the
#               libraries of a `for lib in lib-a.sh lib-b.sh` loop and the lib-path.sh bootstrap.
# `//` and `#` comment lines are skipped. A name computed at run time isn't followed. Every
# reached file must match the list or be one of REVIEW_PIPELINE_EXCEPTIONS below.
# Hooks are found from the `call workflow` lines, so the test names no file the pipeline base
# leaves out and passes in the packaged base too.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1
# shellcheck source=../scripts/lib-review-pipeline.sh
source "$SCRIPTS/lib-review-pipeline.sh" || exit 1

# Files a review uses that stay off the list, one per line, each with its reason. Keep it short:
# a file belongs here only when no change to it can change which reviewers run, what they are
# told, or the verdict. Empty: everything the walk reaches is on the list.
REVIEW_PIPELINE_EXCEPTIONS=""

# _script_path ROOT NAME — the repo-relative path of script NAME: NAME itself when it has an
# ending and exists, else the one file NAME.<ending>, else .conductor/scripts/NAME.
_script_path() {
  local root="$1" name="$2" f
  if [ -f "$root/.conductor/scripts/$name" ]; then
    echo ".conductor/scripts/$name"
    return
  fi
  for f in "$root/.conductor/scripts/$name".*; do
    if [ -f "$f" ]; then
      echo ".conductor/scripts/${f##*/}"
      return
    fi
  done
  echo ".conductor/scripts/$name"
}

# _refs ROOT PATH — the repo-relative paths PATH names, one per line.
_refs() {
  local root="$1" path="$2" file="$1/$2" n
  [ -f "$file" ] || return 0
  case "$path" in
    *.wf)
      grep -vE '^[[:space:]]*//' "$file" | {
        local text
        text=$(cat)
        printf '%s\n' "$text" | sed -n 's|.*run[[:space:]]*=[[:space:]]*"\.conductor/scripts/\([^"]*\)".*|\1|p' \
          | while IFS= read -r n; do _script_path "$root" "$n"; done
        printf '%s\n' "$text" | grep -oE 'call[[:space:]]+workflow[[:space:]]+[A-Za-z0-9_-]+' \
          | awk '{ print ".conductor/workflows/" $3 ".wf" }'
        printf '%s\n' "$text" | grep -oE 'call[[:space:]]+[A-Za-z0-9_-]+' | awk '$2 != "workflow" { print ".conductor/agents/" $2 ".md" }'
        printf '%s\n' "$text" | grep -oE 'with[[:space:]]*=[[:space:]]*\[[^]]*\]' | grep -oE '"[^"]+"' | tr -d '"' \
          | sed 's|^|.conductor/prompts/|; s|$|.md|'
        printf '%s\n' "$text" | grep -oE 'output[[:space:]]*=[[:space:]]*"[^"]+"' | sed 's/.*"\([^"]*\)"/\1/' \
          | sed 's|^|.conductor/schemas/|; s|$|.yaml|'
      }
      ;;
    *.sh)
      grep -vE '^[[:space:]]*#' "$file" | {
        local text
        text=$(cat)
        { printf '%s\n' "$text" | grep -oE 'lib_path[[:space:]]+"?[A-Za-z0-9._-]+' | sed -E 's/^lib_path[[:space:]]+"?//'
          printf '%s\n' "$text" | grep -E '^[[:space:]]*for[[:space:]]+[A-Za-z_]+[[:space:]]+in[[:space:]]' \
            | grep -oE '[A-Za-z0-9_-]+\.sh'
          printf '%s\n' "$text" | grep -oE 'lib-path\.sh' | head -1
        } | while IFS= read -r n; do _script_path "$root" "$n"; done
      }
      ;;
  esac
}

# pipeline_refs ROOT — `PATH<TAB>FROM` for every file the walk reaches (FROM is the file that
# first named it), sorted by path.
pipeline_refs() {
  local root="$1" queue seen="" next="" path ref f
  queue=".conductor/workflows/review-pr.wf"
  for f in "$root"/.conductor/scripts/*; do
    [ -f "$f" ] || continue
    path=".conductor/scripts/${f##*/}"
    [ -z "$(printf '%s\n' "$path" | review_pipeline_files)" ] || queue="$queue
$path"
  done
  local out=""
  while [ -n "$queue" ]; do
    next=""
    while IFS= read -r path; do
      [ -n "$path" ] || continue
      if grep -qxF "$path" <<< "$seen"; then continue; fi
      seen="$seen
$path"
      while IFS= read -r ref; do
        [ -n "$ref" ] || continue
        if ! grep -qxF "$ref" <<< "$(cut -f1 <<< "$out")"; then
          out="$out
$ref	$path"
        fi
        next="$next
$ref"
      done <<< "$(_refs "$root" "$path")"
    done <<< "$queue"
    queue="$next"
  done
  printf '%s\n' "$out" | grep -v '^$' | LC_ALL=C sort
}

# uncovered ROOT [EXCEPTIONS] — the reached files neither on the list nor in EXCEPTIONS
# (default REVIEW_PIPELINE_EXCEPTIONS), as `PATH (named by FROM)`.
uncovered() {
  local exceptions="${2-$REVIEW_PIPELINE_EXCEPTIONS}" path from
  pipeline_refs "$1" | while IFS=$'\t' read -r path from; do
    [ -n "$path" ] || continue
    [ -z "$(printf '%s\n' "$path" | review_pipeline_files)" ] || continue
    if grep -qxF "$path" <<< "$(sed 's/[[:space:]].*//' <<< "$exceptions")"; then continue; fi
    echo "$path (named by $from)"
  done
}

# scratch_tree — a tree whose review-pr.wf runs submit-review, which sources lib-path.sh and
# lib-new-thing.sh (not on the list); prints its root.
scratch_tree() {
  local t
  t=$(scratch_dir)
  mkdir -p "$t/.conductor/workflows" "$t/.conductor/scripts"
  cat > "$t/.conductor/workflows/review-pr.wf" <<'EOF'
workflow review-pr {
  // call review-commented-out
  script submit-review {
    run = ".conductor/scripts/submit-review"
  }
}
EOF
  cat > "$t/.conductor/scripts/submit-review.sh" <<'EOF'
#!/usr/bin/env bash
source "$(dirname "${BASH_SOURCE[0]}")/lib-path.sh" || exit 1
# source "$(lib_path lib-commented-out.sh)"
source "$(lib_path lib-new-thing.sh)" || exit 1
EOF
  printf '#!/usr/bin/env bash\n' > "$t/.conductor/scripts/lib-path.sh"
  printf '#!/usr/bin/env bash\n' > "$t/.conductor/scripts/lib-new-thing.sh"
  echo "$t"
}

case_begin "every file review-pr uses is on the review-pipeline list or a stated exception"
got=$(uncovered "$REPO_ROOT")
[ -z "$got" ] || fail "files review-pr uses that are neither on REVIEW_PIPELINE_RE (lib-review-pipeline.sh) nor in REVIEW_PIPELINE_EXCEPTIONS:
$got"

case_begin "the walk of the real tree reaches the files it should (a parser that finds nothing fails)"
refs=$(pipeline_refs "$REPO_ROOT" | cut -f1)
for want in .conductor/scripts/lib-verify-config.sh .conductor/workflows/hook-before-review.wf \
  .conductor/prompts/review-diff-scope.md .conductor/schemas/review-findings.yaml \
  .conductor/agents/review-architecture.md .conductor/scripts/select-reviewers.sh \
  .conductor/scripts/lib-check-text.sh .conductor/scripts/lib-path.sh \
  .conductor/scripts/accepted-tests.sh .conductor/scripts/lib-removed-tests.sh; do
  grep -qxF "$want" <<< "$refs" || fail "the walk didn't reach $want; it reached:
$refs"
done

case_begin "a listed script that sources an unlisted library is reported"
t=$(scratch_tree)
got=$(uncovered "$t")
assert_eq ".conductor/scripts/lib-new-thing.sh (named by .conductor/scripts/submit-review.sh)" "$got" "uncovered"

case_begin "an unlisted prompt given through with, and a called hook, are reported"
t=$(scratch_tree)
cat > "$t/.conductor/workflows/review-pr.wf" <<'EOF'
workflow review-pr {
  parallel {
    with = ["review-diff-scope", "new-prompt"]
    call review-architecture { retries = 1 }
  }
  call workflow hook-new {
    inputs { pr_number = "{{pr_number}}" }
  }
}
EOF
got=$(uncovered "$t")
case "$got" in *".conductor/prompts/new-prompt.md (named by .conductor/workflows/review-pr.wf)"*) ;;
  *) fail "unlisted prompt not reported: $got" ;; esac
case "$got" in *".conductor/workflows/hook-new.wf (named by .conductor/workflows/review-pr.wf)"*) ;;
  *) fail "unlisted hook not reported: $got" ;; esac
case "$got" in *review-diff-scope* | *review-architecture*) fail "listed files reported: $got" ;; esac

case_begin "a hook that exists is walked: the script it runs is checked too"
t=$(scratch_tree)
printf 'workflow review-pr {\n  call workflow hook-before-review { }\n}\n' > "$t/.conductor/workflows/review-pr.wf"
printf 'workflow hook-before-review {\n  script x {\n    run = ".conductor/scripts/new-check"\n  }\n}\n' \
  > "$t/.conductor/workflows/hook-before-review.wf"
printf '#!/usr/bin/env bash\n' > "$t/.conductor/scripts/new-check.sh"
got=$(uncovered "$t")
case "$got" in *".conductor/scripts/new-check.sh (named by .conductor/workflows/hook-before-review.wf)"*) ;;
  *) fail "a hook's unlisted script not reported: $got" ;; esac

case_begin "a stated exception is not reported"
t=$(scratch_tree)
got=$(uncovered "$t" ".conductor/scripts/lib-new-thing.sh  sets nothing a review reads")
assert_eq "" "$got" "uncovered with the exception"

finish
