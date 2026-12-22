#!/usr/bin/env bash
# measure-verify-order.sh — time verify's lint and build stages in both orders, cold and warm
# (#4114), to choose the default `[stages] order` of .conductor/verify.toml.
#
#   scripts/measure-verify-order.sh [SOURCE_DIR]   (default: the current directory)
#
# It copies SOURCE_DIR's committed tree (git archive HEAD) into a temp dir, so edits made
# while it runs don't change what is built, and builds into two scratch CARGO_TARGET_DIRs,
# one per order, removed at the end:
#
#   lint first:   cargo clippy --workspace --all-targets -- -D warnings, then cargo build
#   build first:  cargo build, then the same clippy
#
# Cold is a run in an empty target dir. Warm is a second run after touching
# conductor-core/src/lib.rs, the crate everything depends on. Each timing is the two commands
# together, in whole seconds, with each command's own time and the highest 1-minute load
# average read before and after each command, so a busy machine can be told apart from a
# slow order. It prints only these four lines, then the core count:
#
#   lint-first cold: 412 s (clippy 300 s, build 112 s), load 3.10
#   ...
#   cores: 12
#
# Cargo's output goes to a log in the temp dir; when a command fails the log is copied to
# $TMPDIR/measure-verify-order-failed.log, named on stderr, and no timing is printed. The runs
# take a long time: two cold workspace builds.
set -uo pipefail

src="${1:-.}"
work=$(mktemp -d "${TMPDIR:-/tmp}/measure-verify-order.XXXXXX") || exit 1
trap 'rm -rf "${work}"' EXIT

mkdir -p "${work}/src"
if ! git -C "${src}" archive HEAD | tar -x -C "${work}/src"; then
  echo "measure-verify-order: could not copy ${src}'s HEAD" >&2
  exit 1
fi
cd "${work}/src" || exit 1
log="${work}/cargo.log"

# load1 — the 1-minute load average (macOS sysctl, else /proc/loadavg, else uptime).
load1() {
  local v
  v=$({ sysctl -n vm.loadavg | tr -d '{}' | awk '{ print $1; exit }'; } 2>/dev/null)
  [ -n "${v}" ] || v=$(awk '{ print $1; exit }' /proc/loadavg 2>/dev/null)
  [ -n "${v}" ] || v=$(uptime | sed -n -E 's/.*load averages?:[[:space:]]*([0-9]+([.,][0-9]+)?).*/\1/p' | tr ',' '.')
  printf '%s' "${v:-0}"
}

max_load="0"
note_load() {
  local l
  l=$(load1)
  max_load=$(awk -v a="${max_load}" -v b="${l}" 'BEGIN { print (b + 0 > a + 0) ? b : a }')
}

# timed NAME CMD... — run CMD with its output in the log; set T to its whole seconds.
timed() {
  local name="$1" t0
  shift
  note_load
  t0=$(date +%s)
  echo "=== ${name}: $*" >> "${log}"
  if ! "$@" >> "${log}" 2>&1; then
    cp "${log}" "${TMPDIR:-/tmp}/measure-verify-order-failed.log"
    echo "measure-verify-order: \`$*\` failed; see ${TMPDIR:-/tmp}/measure-verify-order-failed.log" >&2
    exit 1
  fi
  T=$(($(date +%s) - t0))
  note_load
}

clippy=(cargo clippy --workspace --all-targets -- -D warnings)
build=(cargo build)

# measure ORDER TEMP — one run of ORDER (lint or build first) into target dir TEMP; prints the
# summary line's timing part.
measure() {
  local order="$1" c b
  export CARGO_TARGET_DIR="${work}/target-${order}"
  max_load="0"
  if [ "${order}" = lint ]; then
    timed clippy "${clippy[@]}"; c=$T
    timed build "${build[@]}"; b=$T
  else
    timed build "${build[@]}"; b=$T
    timed clippy "${clippy[@]}"; c=$T
  fi
  printf '%s s (clippy %s s, build %s s), load %s' "$((c + b))" "${c}" "${b}" "${max_load}"
}

lint_cold=$(measure lint) || exit 1
build_cold=$(measure build) || exit 1
touch conductor-core/src/lib.rs
lint_warm=$(measure lint) || exit 1
touch conductor-core/src/lib.rs
build_warm=$(measure build) || exit 1

echo "lint-first cold: ${lint_cold}"
echo "build-first cold: ${build_cold}"
echo "lint-first warm: ${lint_warm}"
echo "build-first warm: ${build_warm}"
echo "cores: $(sysctl -n hw.ncpu 2>/dev/null || nproc 2>/dev/null || echo unknown)"
