#!/usr/bin/env bash
# lib-pin-change.sh unit cases: the release range and the pin parser (#3596).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1
source "$SCRIPTS/lib-review-pipeline.sh" || exit 1
source "$SCRIPTS/lib-pin-change.sh" || exit 1

case_begin "release_range is numeric, ascending, (from, to], ignores non-semver tags"
got=$(printf 'v0.10.0\nv0.9.0\nv0.2.0\nnightly\nv0.11.0\nv0.9.1\n' | release_range 0.9.0 0.11.0 | tr '\n' ' ')
assert_eq "0.9.1 0.10.0 0.11.0 " "$got" "range 0.9.0..0.11.0"

case_begin "release_range with a downgrade lists the releases backed out"
got=$(printf 'v0.25.0\nv0.25.1\nv0.24.0\n' | release_range 0.25.1 0.24.0 | tr '\n' ' ')
assert_eq "0.25.0 0.25.1 " "$got" "downgrade range"

case_begin "pin_at reads the quoted base, ignores comments, flags a bad value"
repo=$(scratch_repo)
cd "$repo" || die "cd failed"
commit_file "$repo" .conductor/pipeline.toml '# base = "9.9.9"
base   =  "0.25.1"  # pinned' "pin"
assert_eq "0.25.1" "$(pin_at HEAD)" "quoted pin"
commit_file "$repo" .conductor/pipeline.toml 'other = "1"' "no key"
assert_eq "" "$(pin_at HEAD)" "missing key"
commit_file "$repo" .conductor/pipeline.toml 'base = "latest"' "bad"
assert_eq "PIN_UNPARSEABLE" "$(pin_at HEAD)" "bad value"
assert_eq "" "$(pin_at HEAD~5 2>/dev/null)" "missing rev"
pin_at HEAD~5 2>/dev/null && fail "a bad rev must fail, not look like no pin"

case_begin "pin_change_section fails on a rev that isn't a commit instead of reporting 'pin added'"
out=$(pin_change_section HEAD~5 HEAD 2>/dev/null); rc=$?
assert_eq "1" "$rc" "exit status"
case "$out" in *"Couldn't read the pin"*) ;; *) fail "no explanation: $out" ;; esac
case "$out" in *"pin added"*) fail "bad rev reported as pin added: $out" ;; esac

finish
