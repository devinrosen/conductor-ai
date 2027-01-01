#!/usr/bin/env bash
# lib-version.sh unit cases: which versions a release branch may carry, and their SemVer order
# (#4294).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1
source "$SCRIPTS/lib-version.sh" || exit 1

case_begin "release_version_valid accepts X.Y, X.Y.Z and X.Y.Z-<pre>"
for v in 0.24.0-alpha 1.2.3-rc.1 1.2 1.2.3 0.24.0-alpha.2 1.0.0-x-y.7 1.0.0-0 10.20.30; do
  release_version_valid "$v" || fail "refused $v"
done

case_begin "release_version_valid refuses an empty suffix, build metadata and anything without a version core"
for v in 0.24.0- 0.24.0+build 0.24.0-alpha+build alpha 1.2-alpha 1.2.3-alpha..1 1.2.3-alpha. \
         1.2.3-.alpha 1.2.3-01 1.2.3-alpha.007 1 1.2.3.4 v1.2.3 "1.2.3-al pha" 1.2.3-alpha_1 ""; do
  if release_version_valid "$v"; then fail "accepted '$v'"; fi
done

# assert_order V... — each version sorts before the next, both ways round, and equals itself.
assert_order() {
  local prev="" v
  for v in "$@"; do
    assert_eq 0 "$(version_cmp "$v" "$v")" "$v == $v"
    if [ -n "$prev" ]; then
      assert_eq -1 "$(version_cmp "$prev" "$v")" "$prev < $v"
      assert_eq 1 "$(version_cmp "$v" "$prev")" "$v > $prev"
      version_lt "$prev" "$v" || fail "version_lt $prev $v is false"
      if version_lt "$v" "$prev"; then fail "version_lt $v $prev is true"; fi
    fi
    prev=$v
  done
}

case_begin "a pre-release sorts before its version and after the one before"
assert_order 0.23.9 0.24.0-alpha 0.24.0 0.24.1-alpha 0.24.1

case_begin "the SemVer spec's precedence chain"
assert_order 1.0.0-alpha 1.0.0-alpha.1 1.0.0-alpha.beta 1.0.0-beta 1.0.0-beta.2 1.0.0-beta.11 \
  1.0.0-rc.1 1.0.0

case_begin "numeric identifiers compare as numbers, before alphanumeric ones"
assert_order 1.0.0-2 1.0.0-10 1.0.0-alpha
assert_order 1.0.0-Z 1.0.0-a

case_begin "the core compares per component, with a missing patch as 0"
assert_order 0.9.9 0.9.10 0.10.0 1.0.0
assert_eq 0 "$(version_cmp 1.2 1.2.0)" "1.2 == 1.2.0"
assert_order 1.2 1.2.1
assert_order 1.2.0-rc.1 1.2
if version_lt 1.2.0 1.2.0; then fail "version_lt of equal versions is true"; fi

finish
