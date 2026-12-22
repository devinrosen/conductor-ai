#!/usr/bin/env bash
# measure-verify-cargo.sh — time verify's cargo checks for a Rust change in conductor-core with
# two conductor binaries, cold and warm (#4205), to compare the runner before and after a change.
#
#   scripts/measure-verify-cargo.sh BEFORE_CONDUCTOR AFTER_CONDUCTOR [SOURCE_DIR]
#
# BEFORE_CONDUCTOR and AFTER_CONDUCTOR are conductor binaries (built from the base commit and
# from the change, for example with `cargo build --bin conductor` into a scratch target dir).
# SOURCE_DIR (default: the current directory) is the repo whose HEAD is measured.
#
# It makes a scratch detached worktree of SOURCE_DIR's HEAD, appends a comment line to one file
# in conductor-core/src/queue/ (uncommitted, so the change is one core file) and, for each
# binary, runs `<binary> pipeline verify --base <HEAD>` four times, before and after taking
# turns:
#
#   cold: in an empty CARGO_TARGET_DIR, twice
#   warm: right after each cold run, with the same file changed again
#
# Build the two binaries in separate target dirs: a second worktree's checkout is older than
# the first build's outputs, so cargo would take the first binary as fresh.
#
# Each run starts only once the 1-minute load average is below the core count (it waits up to
# MEASURE_WAIT seconds, default 1200, then runs anyway and says so). Every run uses a scratch
# CONDUCTOR_HOME with CONDUCTOR_DB_PATH unset, so the real database is never opened.
#
# From each result it reads each check's `seconds` (#4166) and the run's `load_at_start`, and
# prints a markdown table: the median of the two runs per check, binary and mode, the cargo
# total, and the change in %, then the core count and whether sccache is cargo's rustc-wrapper.
# With sccache on, a "cold" target dir still reads sccache's cache: say so with the numbers.
#
# MEASURE_EXPERIMENTS=1 also times, with AFTER_CONDUCTOR's build left warm in the target dir,
# one `cargo nextest run --workspace -E 'package(conductor-core) | package(conductor-cli)'`
# against the two per-crate calls verify makes (proposal 3), and `cargo clippy -p
# conductor-core --all-targets` right after the test-target build (proposal 2).
#
# Verify's and cargo's output go to logs in the temp dir, kept on failure as
# $TMPDIR/measure-verify-cargo-<n>.out. The runs take a long time: four cold workspace builds.
set -uo pipefail

if [ $# -lt 2 ]; then
  echo "usage: $0 BEFORE_CONDUCTOR AFTER_CONDUCTOR [SOURCE_DIR]" >&2
  exit 2
fi
before="$1"
after="$2"
src="${3:-.}"
for b in "${before}" "${after}"; do
  [ -x "${b}" ] || { echo "measure-verify-cargo: ${b} is not an executable" >&2; exit 2; }
done

head=$(git -C "${src}" rev-parse HEAD) || exit 1
work=$(mktemp -d "${TMPDIR:-/tmp}/measure-verify-cargo.XXXXXX") || exit 1
wt="${work}/wt"
cleanup() {
  git -C "${src}" worktree remove --force "${wt}" >/dev/null 2>&1
  rm -rf "${work}"
}
trap cleanup EXIT

git -C "${src}" worktree add -q --detach "${wt}" "${head}" || exit 1
file=$(cd "${wt}" && ls conductor-core/src/queue/*.rs | head -n 1)
[ -n "${file}" ] || { echo "measure-verify-cargo: no conductor-core/src/queue/*.rs" >&2; exit 1; }
echo "// measure-verify-cargo" >> "${wt}/${file}"

export CONDUCTOR_HOME="${work}/home"
unset CONDUCTOR_DB_PATH
mkdir -p "${CONDUCTOR_HOME}"
export CARGO_TARGET_DIR="${work}/target"

cores=$(sysctl -n hw.ncpu 2>/dev/null || nproc 2>/dev/null || echo 1)

# load1 — the 1-minute load average (macOS sysctl, else /proc/loadavg, else uptime).
load1() {
  local v
  v=$({ sysctl -n vm.loadavg | tr -d '{}' | awk '{ print $1; exit }'; } 2>/dev/null)
  [ -n "${v}" ] || v=$(awk '{ print $1; exit }' /proc/loadavg 2>/dev/null)
  [ -n "${v}" ] || v=$(uptime | sed -n -E 's/.*load averages?:[[:space:]]*([0-9]+([.,][0-9]+)?).*/\1/p' | tr ',' '.')
  printf '%s' "${v:-0}"
}

# wait_quiet — wait until the load is below the core count, at most MEASURE_WAIT seconds.
wait_quiet() {
  local waited=0 limit="${MEASURE_WAIT:-1200}"
  while awk -v l="$(load1)" -v c="${cores}" 'BEGIN { exit !(l + 0 >= c + 0) }'; do
    if [ "${waited}" -ge "${limit}" ]; then
      echo "measure-verify-cargo: load $(load1) still at or above ${cores} cores after ${limit} s; running anyway" >&2
      return
    fi
    sleep 15
    waited=$((waited + 15))
  done
}

rows="${work}/rows.tsv" # label mode n check seconds
loads="${work}/loads.tsv"
n=0

# run_verify LABEL BINARY MODE — one verify run; appends its checks to rows.
run_verify() {
  local label="$1" bin="$2" mode="$3" out json
  n=$((n + 1))
  out="${work}/run-${n}.out"
  wait_quiet
  (cd "${wt}" && FEATURE_BASE_BRANCH="${head}" "${bin}" pipeline verify --repo "${wt}" --base "${head}") > "${out}" 2>&1
  json=$(sed -n '/^<<<FLOW_OUTPUT>>>$/,/^<<<END_FLOW_OUTPUT>>>$/p' "${out}" | sed '1d;$d')
  if ! jq -e '.checks' >/dev/null 2>&1 <<< "${json}"; then
    cp "${out}" "${TMPDIR:-/tmp}/measure-verify-cargo-${n}.out"
    echo "measure-verify-cargo: ${label} ${mode} gave no result; see ${TMPDIR:-/tmp}/measure-verify-cargo-${n}.out" >&2
    exit 1
  fi
  if ! jq -e '[.checks[] | select(.status == "fail")] | length == 0' >/dev/null <<< "${json}"; then
    cp "${out}" "${TMPDIR:-/tmp}/measure-verify-cargo-${n}.out"
    echo "measure-verify-cargo: ${label} ${mode} had a failing check; see ${TMPDIR:-/tmp}/measure-verify-cargo-${n}.out" >&2
  fi
  jq -r --arg l "${label}" --arg m "${mode}" --arg n "${n}" \
    '.checks[] | select(.status != "skipped") | [$l, $m, $n, .name, (.seconds // 0)] | @tsv' <<< "${json}" >> "${rows}"
  jq -r --arg l "${label}" --arg m "${mode}" '[$l, $m, .load_at_start] | @tsv' <<< "${json}" >> "${loads}"
  jq -r --arg l "${label}" '.checks[] | select(.name | startswith("cargo nextest")) | "\($l): \(.name): \(.summary)"' <<< "${json}" > "${work}/nextest-${label}.txt"
}

# Before and after take turns, so a change in the machine's load hits both alike.
for _ in 1 2; do
  for pair in "before:${before}" "after:${after}"; do
    label="${pair%%:*}"
    bin="${pair#*:}"
    rm -rf "${CARGO_TARGET_DIR}"
    run_verify "${label}" "${bin}" cold
    echo "// measure-verify-cargo" >> "${wt}/${file}"
    run_verify "${label}" "${bin}" warm
  done
done

# median of the two runs per label, mode and check (the mean of two); the total per run first.
awk -F'\t' '
  { key = $1 FS $2 FS $4; sum[key] += $5; cnt[key]++; checks[$4] = 1
    run = $1 FS $2 FS $3; tot[run] += $5; runlm[run] = $1 FS $2 }
  END {
    for (r in tot) { tk = runlm[r] FS "TOTAL"; sum[tk] += tot[r]; cnt[tk]++ }
    for (k in sum) printf "%s\t%.1f\n", k, sum[k] / cnt[k]
  }' "${rows}" > "${work}/med.tsv"

val() { awk -F'\t' -v l="$1" -v m="$2" -v c="$3" '$1 == l && $2 == m && $3 == c { print $4 }' "${work}/med.tsv"; }
pct() { awk -v a="$1" -v b="$2" 'BEGIN { if (a == "" || b == "" || a + 0 == 0) print "–"; else printf "%+.0f%%", (b - a) / a * 100 }'; }

echo "| Check | Before cold | After cold | Before warm | After warm |"
echo "|---|---:|---:|---:|---:|"
cut -f4 "${rows}" | awk '!seen[$0]++' | while IFS= read -r c; do
  echo "| ${c} | $(val before cold "${c}") | $(val after cold "${c}") | $(val before warm "${c}") | $(val after warm "${c}") |"
done
bc=$(val before cold TOTAL); ac=$(val after cold TOTAL); bw=$(val before warm TOTAL); aw=$(val after warm TOTAL)
echo "| **Total** | **${bc}** | **${ac}** ($(pct "${bc}" "${ac}")) | **${bw}** | **${aw}** ($(pct "${bw}" "${aw}")) |"
echo
echo "Seconds, the median of two runs each. load_at_start: $(awk -F'\t' '{ printf "%s%s %s %s", sep, $1, $2, $3; sep = ", " }' "${loads}")"
wrapper="${RUSTC_WRAPPER:-}"
[ -n "${wrapper}" ] || wrapper=$(grep -s -h 'rustc-wrapper' "${wt}/.cargo/config.toml" "${CARGO_HOME:-${HOME}/.cargo}/config.toml" | head -n 1)
case "${wrapper}" in *sccache*) sc=on ;; *) sc=off ;; esac
echo "cores: ${cores}; sccache: ${sc}"
echo "nextest summaries (last run of each):"
cat "${work}/nextest-before.txt" "${work}/nextest-after.txt" | sed 's/^/- /'

if [ "${MEASURE_EXPERIMENTS:-0}" = 1 ]; then
  feats=$(cd "${wt}" && "${after}" pipeline verify-config --format json \
    | jq -r '[.features[]? as $l | $l.values[] | "\($l.key)/\(.)"] | unique | join(",")') \
    || echo "measure-verify-cargo: reading the workspace features failed; the experiments run without them" >&2
  fa=()
  if [ -n "${feats}" ]; then
    fa=(--features "${feats}")
  else
    echo "measure-verify-cargo: no workspace features found; the experiments aren't comparable to verify's runs" >&2
  fi
  xlog="${work}/experiments.log"
  # timed CMD... — prints whole seconds.
  timed() {
    local t0
    t0=$(date +%s)
    (cd "${wt}" && "$@") >> "${xlog}" 2>&1 || echo "measure-verify-cargo: \`$*\` failed (see ${xlog})" >&2
    echo $(($(date +%s) - t0))
  }
  echo
  echo "Experiments (after's build warm in the target dir):"
  echo "// measure-verify-cargo" >> "${wt}/${file}"
  wait_quiet
  t_build=$(timed cargo test --workspace --no-run ${fa[@]+"${fa[@]}"})
  t_core=$(timed cargo nextest run --workspace --no-fail-fast ${fa[@]+"${fa[@]}"} -E 'package(conductor-core)')
  t_cli=$(timed cargo nextest run --workspace --no-fail-fast ${fa[@]+"${fa[@]}"} -E 'package(conductor-cli)')
  t_both=$(timed cargo nextest run --workspace --no-fail-fast ${fa[@]+"${fa[@]}"} -E 'package(conductor-core) | package(conductor-cli)')
  echo "- proposal 3: per-crate nextest calls $((t_core + t_cli)) s (core ${t_core} s, cli ${t_cli} s), one call ${t_both} s ($(pct "$((t_core + t_cli))" "${t_both}")); test-target build first ${t_build} s"
  echo "// measure-verify-cargo" >> "${wt}/${file}"
  wait_quiet
  t_build=$(timed cargo test --workspace --no-run ${fa[@]+"${fa[@]}"})
  t_clippy=$(timed cargo clippy -p conductor-core --all-targets -- -D warnings)
  echo "- proposal 2: clippy -p conductor-core after the test-target build (${t_build} s): ${t_clippy} s"
fi
