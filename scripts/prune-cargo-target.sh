#!/usr/bin/env bash
# prune-cargo-target.sh — delete old build units from the shared cargo target dir's debug/
# profile (#3685). build.sh, restart.sh, install-cli.sh, install-web.sh and trace.sh share
# CARGO_TARGET_DIR=~/.conductor/cargo-target (#2271), and without this nothing ever removes
# an old build from it: it reached 27 GB, one set of artifacts per version and feature
# combination. build.sh runs it before `cargo build`, so restart.sh gets it too.
#
#   scripts/prune-cargo-target.sh [--days N] [--dry-run] [--target-dir DIR]
#
# Target dir: --target-dir, else $CARGO_TARGET_DIR, else ~/.conductor/cargo-target.
# Age: --days, else CONDUCTOR_CARGO_PRUNE_DAYS, else 14. 0 (or `off`) turns the prune off;
# a value that isn't a non-negative integer exits 2.
#
# Cargo names each build unit's outputs with a 16-hex-digit metadata hash:
# deps/libfoo-<hash>.rlib, deps/foo-<hash>, build/foo-<hash>/, .fingerprint/foo-<hash>/,
# incremental/foo-<hash>/. A unit is recent when any file under any of its entries changed in
# the last N days; every entry of a unit that isn't recent is deleted, so a unit is never
# half-deleted. Entries without a hash, the top-level binaries (debug/conductor-tui, which
# restart.sh execs), debug/examples and release/ are never touched.
#
# The deletion runs while holding cargo's own flock on debug/.cargo-lock, so a build that
# starts meanwhile waits for it. When a build already holds the lock, the prune prints a skip
# line and exits 0. Without perl it falls back to skipping while any cargo process runs.
set -uo pipefail

UNIT_DIRS="deps build .fingerprint incremental"

usage() {
  echo "usage: prune-cargo-target.sh [--days N] [--dry-run] [--target-dir DIR]" >&2
  echo "       CONDUCTOR_CARGO_PRUNE_DAYS=N sets the age (default 14); 0 turns the prune off" >&2
  exit 2
}

days=""
dry_run=0
target_dir=""
locked_run=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --days)
      [ "$#" -ge 2 ] || usage
      days=$2
      shift 2
      ;;
    --dry-run)
      dry_run=1
      shift
      ;;
    --target-dir)
      [ "$#" -ge 2 ] || usage
      target_dir=$2
      shift 2
      ;;
    # Internal: the re-run under the lock holder.
    --locked-run)
      locked_run=1
      shift
      ;;
    -h | --help) usage ;;
    *) usage ;;
  esac
done

[ -n "$days" ] || days="${CONDUCTOR_CARGO_PRUNE_DAYS:-14}"
case "$days" in
  off | OFF) exit 0 ;;
  '' | *[!0-9]*)
    echo "error: the prune age must be a non-negative number of days or 'off', got '$days'" >&2
    usage
    ;;
esac
days=$((10#$days))
[ "$days" -gt 0 ] || exit 0

[ -n "$target_dir" ] || target_dir="${CARGO_TARGET_DIR:-$HOME/.conductor/cargo-target}"
debug="$target_dir/debug"
[ -d "$debug" ] || exit 0

case "$target_dir" in
  "$HOME"/*) shown_dir="~${target_dir#"$HOME"}/debug" ;;
  *) shown_dir="$debug" ;;
esac

skip_line="==> cargo-target is in use by a cargo build; skipping prune"

# Take the lock, then re-run this script under it. perl holds the flock and waits for the
# child (system, not exec: exec would close the lock's fd), so the lock covers the whole
# deletion. Exit 75 means a cargo build holds the lock; 76 means the lock file can't be opened
# (perl has already said why), which skips the prune with a non-zero exit.
if [ "$locked_run" -eq 0 ]; then
  args=(--locked-run --days "$days" --target-dir "$target_dir")
  [ "$dry_run" -eq 0 ] || args+=(--dry-run)
  if command -v perl >/dev/null 2>&1; then
    perl -MFcntl=:flock -e '
      my $lock = shift;
      open(my $fh, ">>", $lock) or do { print STDERR "warning: cannot open $lock: $!; skipping prune\n"; exit 76 };
      flock($fh, LOCK_EX | LOCK_NB) or exit 75;
      my $rc = system(@ARGV);
      exit($rc == -1 ? 1 : ($rc & 127) ? 1 : $rc >> 8);
    ' "$debug/.cargo-lock" bash "$0" "${args[@]}"
    rc=$?
    if [ "$rc" -eq 75 ]; then
      echo "$skip_line"
      exit 0
    fi
    exit "$rc"
  fi
  # No perl: skip while any cargo process runs.
  if pgrep -x cargo >/dev/null 2>&1; then
    echo "$skip_line"
    exit 0
  fi
  bash "$0" "${args[@]}"
  exit $?
fi

# --- the prune, under the lock ---

cd "$debug" || exit 1
work=$(mktemp -d "${TMPDIR:-/tmp}/prune-cargo-target.XXXXXX") || exit 1
trap 'rm -rf "$work"' EXIT

dirs=()
for d in $UNIT_DIRS; do
  [ -d "$d" ] && dirs+=("$d")
done
[ "${#dirs[@]}" -gt 0 ] || {
  echo "==> cargo-target: nothing older than $days days to prune"
  exit 0
}

# hash_of — read DIR/ENTRY[/...] paths, print "HASH<TAB>DIR/ENTRY" for each whose top-level
# entry carries a cargo hash.
hash_of() {
  sed -nE 's#^(\./)?([^/]+/[^/]+).*$#\2#p' |
    sed -nE 's#^([^/]+/.*-([0-9a-f]{16}))(\.[^/]*)?$#\2	&#p'
}

# Every hashed top-level entry.
scan_failed() {
  echo "error: could not scan $shown_dir ($1); skipping prune, nothing was deleted" >&2
  exit 1
}
find "${dirs[@]}" -mindepth 1 -maxdepth 1 -print | hash_of | sort -u > "$work/entries" ||
  scan_failed "listing entries"
# Hashes with any path changed in the last N days, at any depth.
find "${dirs[@]}" -mindepth 1 -mtime -"$days" -print | hash_of | cut -f1 | sort -u > "$work/recent" ||
  scan_failed "finding recently used builds"
# Entries whose hash isn't recent. The recent list is told apart by its name, not by
# NR == FNR, which is also true for the entries when the recent list is empty (no unit used
# within the cutoff) and would then keep everything.
awk -F'\t' -v recent="$work/recent" 'FILENAME == recent { r[$1] = 1; next } !($1 in r) { print $2 }' \
  "$work/recent" "$work/entries" > "$work/doomed" ||
  scan_failed "choosing entries to delete"

count=$(wc -l < "$work/doomed" | tr -d ' ')
if [ "$count" -eq 0 ]; then
  echo "==> cargo-target: nothing older than $days days to prune"
  exit 0
fi

kb=$(tr '\n' '\0' < "$work/doomed" | xargs -0 du -sk 2>/dev/null | awk '{ s += $1 } END { print s + 0 }')
freed=$(awk -v k="$kb" 'BEGIN {
  if (k >= 1048576) printf "%.1f GB", k / 1048576
  else if (k >= 1024) printf "%.1f MB", k / 1024
  else printf "%d KB", k
}')

# Crate names, most entries first: strip the hash and extension, a library's `lib` prefix,
# and fold - to _ so deps, build and .fingerprint entries of one crate count together.
names=$(sed -E 's#^([^/]+)/(.*)-[0-9a-f]{16}(\.[^/]*)?$#\1 \2 \3#' "$work/doomed" |
  awk '{
    n = $2
    if ($1 == "deps" && $3 ~ /^\.(rlib|rmeta|so|dylib|a)$/ && n ~ /^lib/) n = substr(n, 4)
    gsub(/-/, "_", n)
    c[n]++
  } END { for (n in c) print c[n] "\t" n }' |
  sort -t '	' -k1,1nr -k2,2 | cut -f2 |
  awk 'NR <= 10 { out = out (NR > 1 ? ", " : "") $0 } NR == 11 { out = out ", …" } END { print out }')

if [ "$dry_run" -eq 1 ]; then
  echo "==> Would prune $count build artifacts older than $days days from $shown_dir (would free $freed): $names"
  exit 0
fi

if ! tr '\n' '\0' < "$work/doomed" | xargs -0 rm -rf 2> "$work/rm.err"; then
  remaining=0
  while IFS= read -r entry; do
    if [ -e "$entry" ]; then
      remaining=$((remaining + 1))
      [ "$remaining" -gt 5 ] || echo "warning: could not remove $shown_dir/$entry" >&2
    fi
  done < "$work/doomed"
  [ -s "$work/rm.err" ] && head -n 5 "$work/rm.err" >&2
  echo "warning: $remaining of $count cargo-target entries could not be removed from $shown_dir" >&2
  count=$((count - remaining))
  echo "==> Pruned only $count build artifacts older than $days days from $shown_dir (freed up to $freed): $names"
  exit 1
fi
echo "==> Pruned $count build artifacts older than $days days from $shown_dir (freed $freed): $names"
