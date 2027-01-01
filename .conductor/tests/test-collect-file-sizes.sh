#!/usr/bin/env bash
# collect-file-sizes.sh in scratch repos: the 200 biggest files, biggest first, are kept by a
# reader that reads the sorted list to the end, so a repo with many files never ends sort with
# SIGPIPE and the step with exit 141 (#4543).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

run_sizes() {
  run_script collect-file-sizes.sh "$@"
}

# table_rows — the table rows of the context, header and separator left out.
table_rows() {
  flow_output | jq -r '.context' | grep '^| ' | grep -v -e '^| File | Lines |$' -e '^|------|'
}

case_begin "a repo whose sorted file list is over 200 KB: 20 runs exit 0, with the 200 biggest files, biggest first (#4543)"
repo=$(scratch_repo)
cd "$repo" || die "cd failed"
# Paths of about 250 bytes keep the file count, and the run time, down.
dir="src/$(awk 'BEGIN { for (i = 0; i < 110; i++) printf "d" }')/$(awk 'BEGIN { for (i = 0; i < 110; i++) printf "e" }')"
mkdir -p "$dir"
for ((i = 0; i < 850; i++)); do
  f="$dir/file-$(printf '%04d' "$i")-padded-to-a-long-name.rs"
  if [ "$i" -lt 10 ]; then
    # The ten biggest: file 9 has the most lines.
    awk -v n=$((1000 + i)) 'BEGIN { for (j = 0; j < n; j++) print "x" }' > "$f"
  else
    echo "x" > "$f"
  fi
done
git add -A && git commit -q -m "many files"
list_bytes=$(git ls-files | awk '{ print "1\t" $0 }' | wc -c | tr -d ' ')
assert_eq "yes" "$([ "$list_bytes" -ge 204800 ] && echo yes || echo no)" "a sorted list of at least 200 KB (got $list_bytes bytes)"
good_runs=0
for ((i = 0; i < 20; i++)); do
  run_sizes
  [ "$EXIT" -eq 0 ] && good_runs=$((good_runs + 1))
done
assert_eq "20" "$good_runs" "runs of 20 that exit 0"
assert_marker has_files
assert_context_contains "Found 200 source files."
assert_eq "200" "$(table_rows | wc -l | tr -d ' ')" "table rows"
assert_eq "| $dir/file-0009-padded-to-a-long-name.rs | 1009 |" "$(table_rows | head -n 1)" "first row"
assert_eq "| $dir/file-0000-padded-to-a-long-name.rs | 1000 |" "$(table_rows | sed -n 10p)" "tenth row"
assert_eq "| 1 |" "$(table_rows | sed -n 11p | sed 's/^.* \(| [0-9]* |\)$/\1/')" "eleventh row's lines"

case_begin "a repo with fewer than 200 files lists them all, biggest first"
repo=$(scratch_repo)
cd "$repo" || die "cd failed"
printf 'a\nb\nc\n' > big.rs
printf 'a\n' > small.rs
git add -A && git commit -q -m "two files"
run_sizes
assert_exit 0
assert_marker has_files
assert_context_contains "Found 2 source files."
assert_eq "$(printf '| big.rs | 3 |\n| small.rs | 1 |')" "$(table_rows)" "table rows"

finish
