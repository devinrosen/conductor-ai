#!/usr/bin/env bash
# lib-finish-backup.sh — finish.sh's backup of the installed conductor before the install, and
# its trial of the new build's migration on a copy of the database (#4698). Sourced by
# finish.sh after the pull, with lib-branch-home.sh (real_db_path, real_schema_versions,
# schema_version_of, schema_changes, db_copy_out_of_wal). Uses finish.sh's die, v (the version being installed) and
# backup_keep (FINISH_BACKUP_KEEP, checked at startup).
#
# The backup of version P (the installed conductor's) goes to <root>/P, where <root> is
# $FINISH_BACKUP_DIR, else ${CONDUCTOR_HOME:-~/.conductor}/backups. It holds the installed
# `conductor`, `conductor-tui` when an old one is still installed in cargo's bin folder (mode 700), config.toml and conductor.db (600);
# the database through sqlite3's online backup, so what is only in the WAL is in it. It is made
# in <root>/P.partial (700), which an earlier unfinished try may have left and which is replaced;
# `PRAGMA quick_check` must say ok, then made-by-finish.json ({"version","time"}) is written last
# and the folder is renamed to <root>/P. A folder <root>/P is never overwritten: with the mark it
# is kept, without it the run stops. Only folders with the mark count for the retention, which
# keeps the newest backup_keep by the mark's time.
#
#   backup_init PREV       — sets bk_root, bk_dir, bk_partial, bk_db, bk_cfg, bk_tui (the
#                            installed TUI, or empty), the sources and their sizes (bk_srcs,
#                            bk_kb, bk_db_kb).
#   compute_trial NEW      — before the pause: compares the schema versions the new build NEW
#                            supports with the database's; sets trial (0/1) and trial_why, and
#                            newer (0/1) and newer_why: a version higher than the database's,
#                            or a table the database lacks (#4702).
#   backup_existing        — keeps a marked folder (bk_kept=1) or stops on an unmarked one.
#   check_space            — stops when the free space is under what is copied (plus the
#                            trial's copy) plus 10%.
#   make_backup            — makes the backup; stops before the install when it or its check fails.
#   run_trial NEW          — opens a copy of the database with the new build in a scratch
#                            CONDUCTOR_HOME under the root (CONDUCTOR_DB_PATH unset), runs
#                            quick_check on it and removes it; stops when either fails. It
#                            takes the copy out of WAL mode (db_copy_out_of_wal) before each
#                            reading of its schema versions, so a read-only sqlite3 can open it
#                            (#4813); a failed reading names sqlite's reason, and the run goes on.
#   prune_backups          — after a clean install and database check: keeps the newest
#                            backup_keep folders with the mark and removes the older ones.
#   remove_tui             — after the install: removes an installed conductor-tui, which was
#                            removed in 0.56.0 and can't open a newer database, and says so,
#                            naming the backup that holds its copy. Prints nothing when none is
#                            installed; a failed removal is only a warning. Also with --no-backup.
#   dry_run_backup PREV    — prints what the above would do; writes and builds nothing.
#   dry_run_tui            — prints whether remove_tui would remove a TUI.

bk_mark=made-by-finish.json
bk_kept=0
trial=0
trial_why=
newer=0
newer_why=
trial_dir=

# human KB — a size for a person: KB under 1 MB, else MB (rounded up).
human() {
  if (( $1 < 1024 )); then printf '%s KB' "$1"; else printf '%s MB' $(( ($1 + 1023) / 1024 )); fi
}

# file_kb FILE — FILE's size in KB, rounded up (0 for a missing file).
file_kb() {
  local b
  [[ -e $1 ]] || { echo 0; return 0; }
  b=$(wc -c <"$1" | tr -d ' ')
  echo $(( (b + 1023) / 1024 ))
}

# has_mark DIR — DIR holds finish.sh's mark: a regular made-by-finish.json with a version and a time.
has_mark() {
  [[ -f $1/$bk_mark && ! -L $1/$bk_mark ]] \
    && jq -e '(.version | type == "string") and (.time | type == "string")' "$1/$bk_mark" >/dev/null 2>&1
}

# free_kb PATH — the free space, in KB, of the file system PATH is on (or would be, once made).
free_kb() {
  local d=$1
  while [[ ! -d $d ]]; do d=$(dirname "$d"); done
  df -Pk "$d" 2>/dev/null | awk 'NR == 2 { print $4 }'
}

# tui_path — where an installed conductor-tui is: cargo's bin folder. Never another one on PATH,
# so the backup and the removal name the same file.
tui_path() { printf '%s/bin/conductor-tui' "${CARGO_HOME:-$HOME/.cargo}"; }

backup_init() {
  local prev=$1 p
  bk_root=${FINISH_BACKUP_DIR:-${CONDUCTOR_HOME:-$HOME/.conductor}/backups}
  bk_dir=$bk_root/$prev
  bk_partial=$bk_dir.partial
  bk_db=$(real_db_path)
  bk_cfg=${CONDUCTOR_HOME:-$HOME/.conductor}/config.toml
  # Sources, one "name<TAB>path" each; the database is copied apart, through sqlite3.
  bk_srcs=()
  bk_kb=0
  p=$(command -v conductor 2>/dev/null) || p=
  if [[ $p == /* ]]; then
    bk_srcs+=("conductor	$p")
    bk_kb=$(( bk_kb + $(file_kb "$p") ))
  fi
  bk_tui=$(tui_path)
  if [[ -f $bk_tui ]]; then
    bk_srcs+=("conductor-tui	$bk_tui")
    bk_kb=$(( bk_kb + $(file_kb "$bk_tui") ))
  else
    bk_tui=
  fi
  [[ ! -f $bk_cfg ]] || { bk_srcs+=("config.toml	$bk_cfg"); bk_kb=$(( bk_kb + $(file_kb "$bk_cfg") )); }
  bk_db_kb=0
  # The database and its WAL: an upper bound of the copy's size.
  [[ ! -f $bk_db ]] || bk_db_kb=$(( $(file_kb "$bk_db") + $(file_kb "$bk_db-wal") ))
  bk_kb=$(( bk_kb + bk_db_kb ))
}

# compute_trial NEW — trial=1 when a schema the new build NEW supports differs from the
# database's (one the database lacks included); newer=1 when it is higher, or the database lacks
# it, so the old conductor would be locked out. A version that can't be read stops the run.
compute_trial() {
  local out real name table want have err
  trial=0 trial_why= newer=0 newer_why=
  local errf
  errf=$(mktemp) || die "could not make a temporary file; nothing is paused or installed"
  out=$("$1" pipeline schema-versions 2>"$errf" </dev/null) \
    || { err=$(head -n1 "$errf"); rm -f "$errf"; die "the new build can't list its schema versions ($1 pipeline schema-versions failed${err:+: $err}); nothing is paused or installed"; }
  rm -f "$errf"
  printf '%s\n' "$out" | awk -F '\t' 'NF != 3 || $3 !~ /^[0-9]+$/ { bad = 1 } $1 == "conductor" { own = 1 } END { exit (bad || !own) }' \
    || die "the new build printed no readable list of schema versions (${out%%$'\n'*}); nothing is paused or installed"
  real=$(real_schema_versions) \
    || die "could not read the schema versions of the database at $bk_db ($real); nothing is paused or installed (--no-backup installs without the backup and the trial)"
  while IFS=$'\t' read -r name table want; do
    [[ -n $table ]] || continue
    have=$(schema_version_of "$real" "$table")
    [[ $have != "$want" ]] || continue
    trial=1
    trial_why="${trial_why:+$trial_why, }$name schema $have -> $want"
    if [[ $have == none ]] || { [[ $have =~ ^[0-9]+$ ]] && (( want > have )); }; then
      newer=1
      newer_why="${newer_why:+$newer_why, }$name schema $have -> $want"
    fi
  done <<<"$out"
  if [[ $trial == 1 ]]; then
    echo "the new build changes the database ($trial_why): it is tried on a copy before the install"
  else
    echo "the new build has the database's schema versions: no migration trial"
  fi
}

backup_existing() {
  bk_kept=0
  [[ -e $bk_dir || -L $bk_dir ]] || return 0
  if [[ -d $bk_dir && ! -L $bk_dir ]] && has_mark "$bk_dir"; then
    echo "a backup of conductor ${bk_dir##*/} made by finish.sh exists: $bk_dir; keeping it"
    bk_kept=1
    return 0
  fi
  die "$bk_dir exists, but finish.sh didn't make it (it has no $bk_mark); look at it and move it away, or run with --no-backup; nothing is installed"
}

# space_need_kb — KB the backup needs: the copy (unless kept), the trial's second database
# copy when trial=1, plus 10%. The one place both the real run and --dry-run get it.
space_need_kb() {
  local need=0
  [[ $bk_kept == 1 ]] || need=$bk_kb
  [[ $trial == 0 ]] || need=$(( need + bk_db_kb ))
  echo $(( need + (need + 9) / 10 ))
}

check_space() {
  local need have
  need=$(space_need_kb)
  have=$(free_kb "$bk_root")
  [[ $have =~ ^[0-9]+$ ]] || die "could not read the free space in $bk_root (df -Pk); nothing is copied or installed"
  (( have >= need )) \
    || die "not enough free space for the backup in $bk_root: need $(human "$need"), have $(human "$have"); nothing is copied or installed (FINISH_BACKUP_DIR puts it on another disk; --no-backup leaves it out)"
}

# _make_backup PREV — in a subshell with umask 077; prints why and returns 1 on a failure.
_make_backup() {
  local s name src check
  mkdir -p -- "$bk_root" || { echo "could not create $bk_root"; return 1; }
  rm -rf -- "$bk_partial" || { echo "could not remove the unfinished $bk_partial"; return 1; }
  mkdir -m 700 -- "$bk_partial" || { echo "could not create $bk_partial"; return 1; }
  for s in "${bk_srcs[@]+"${bk_srcs[@]}"}"; do
    name=${s%%$'\t'*} src=${s#*$'\t'}
    cp -- "$src" "$bk_partial/$name" || { echo "could not copy $src"; return 1; }
    if [[ $name == config.toml ]]; then chmod 600 "$bk_partial/$name"; else chmod 700 "$bk_partial/$name"; fi \
      || { echo "could not set the mode of $bk_partial/$name"; return 1; }
  done
  if [[ -f $bk_db ]]; then
    check=$(sqlite3 -readonly "$bk_db" ".backup '$bk_partial/conductor.db'" 2>&1) \
      || { echo "sqlite3 .backup of $bk_db: ${check%%$'\n'*}"; return 1; }
    chmod 600 "$bk_partial/conductor.db" || { echo "could not set the mode of the database copy"; return 1; }
    # Read-write, so the copy's -wal and -shm are removed when it closes.
    check=$(sqlite3 "$bk_partial/conductor.db" "PRAGMA quick_check" 2>&1) || check="sqlite3 failed: $check"
    [[ $check == ok ]] || { echo "PRAGMA quick_check on the copy: ${check%%$'\n'*}"; return 1; }
  fi
  jq -n --arg version "$1" --arg time "$(date -u +%Y-%m-%dT%H:%M:%SZ)" '{version: $version, time: $time}' \
    >"$bk_partial/$bk_mark" && chmod 600 "$bk_partial/$bk_mark" || { echo "could not write $bk_mark"; return 1; }
  mv -- "$bk_partial" "$bk_dir" || { echo "could not rename $bk_partial to $bk_dir"; return 1; }
}

make_backup() {
  local why
  if ! why=$(umask 077 && _make_backup "${bk_dir##*/}" 2>&1); then
    die "the backup failed: ${why%%$'\n'*}; nothing is installed (the unfinished copy in $bk_partial is replaced on the next run)"
  fi
  echo "backup of conductor ${bk_dir##*/}: $bk_dir ($(human "$(du -sk "$bk_dir" | awk '{print $1}')"))"
}

# trial_fail WHY — remove the scratch home and stop, naming the backup.
trial_fail() {
  [[ -z $trial_dir ]] || rm -rf -- "$trial_dir"
  trial_dir=
  echo "error: the new build ($v) could not open a copy of the database: $1" >&2
  echo "nothing is installed, and the new build didn't open the real database; the backup: $bk_dir" >&2
  exit 1
}

run_trial() {
  local new=$1 err before after changes check why=
  trial_dir=$(mktemp -d "$bk_root/.trial-${bk_dir##*/}.XXXXXX") \
    || die "could not create a scratch folder for the migration trial in $bk_root; nothing is installed"
  if [[ $bk_kept == 0 && -f $bk_dir/conductor.db ]]; then
    err=$(cp -- "$bk_dir/conductor.db" "$trial_dir/conductor.db" 2>&1) || trial_fail "could not copy the backup's database: $err"
  else
    # A kept backup is older than the database and stays untouched: copy the database itself.
    err=$(sqlite3 -readonly "$bk_db" ".backup '$trial_dir/conductor.db'" 2>&1) \
      || trial_fail "could not copy the database: ${err%%$'\n'*}"
  fi
  if [[ -f $bk_cfg ]]; then
    err=$(cp -- "$bk_cfg" "$trial_dir/config.toml" 2>&1) || trial_fail "could not copy config.toml: $err"
  fi
  # The helper without the override: its real database is bk_db, which it refuses.
  before=$(db_copy_out_of_wal "$trial_dir/conductor.db" \
    && CONDUCTOR_DB_PATH="$trial_dir/conductor.db" real_schema_versions) || { why=$before; before=unreadable; }
  if ! err=$(env -u CONDUCTOR_DB_PATH CONDUCTOR_HOME="$trial_dir" "$new" queue status --json 2>&1 >/dev/null </dev/null); then
    trial_fail "$(grep -m1 -i -E 'error|migration|schema' <<<"$err" || printf '%s' "${err%%$'\n'*}")"
  fi
  check=$(sqlite3 "$trial_dir/conductor.db" "PRAGMA quick_check" 2>&1) || check="sqlite3 failed: $check"
  [[ $check == ok ]] || trial_fail "PRAGMA quick_check on the migrated copy: ${check%%$'\n'*}"
  # The new build may have put the copy back in WAL mode.
  after=$(db_copy_out_of_wal "$trial_dir/conductor.db" \
    && CONDUCTOR_DB_PATH="$trial_dir/conductor.db" real_schema_versions) || { why=${why:-$after}; after=unreadable; }
  if [[ $before == unreadable || $after == unreadable ]]; then
    changes="could not read the schema versions of the copy (${why:-no reason given}), so what changed is unknown"
  else
    # Only the list of changes gets the arrows: sqlite's reason above stays as it wrote it.
    changes=$(schema_changes "$before" "$after" | sed 's/ to / -> /g')
  fi
  rm -rf -- "$trial_dir"
  trial_dir=
  echo "the new build opened a copy of the database: ${changes:-no schema changed}"
}

# join_and WORD... — "a", "a and b", "a, b and c".
join_and() {
  local out= i
  for (( i = 1; i <= $#; i++ )); do
    if (( i == 1 )); then out=${!i}; elif (( i == $# )); then out+=" and ${!i}"; else out+=", ${!i}"; fi
  done
  printf '%s' "$out"
}

# marked_backups — "time<TAB>name" of each folder with the mark directly under the root, newest
# first. Not a symlink, a .partial or a dot folder (the trial's scratch homes).
marked_backups() {
  local d name
  [[ -d $bk_root ]] || return 0
  for d in "$bk_root"/*; do
    name=${d##*/}
    [[ -d $d && ! -L $d && $name != *.partial ]] || continue
    has_mark "$d" || continue
    printf '%s\t%s\n' "$(jq -r .time "$d/$bk_mark")" "$name"
  done | sort -r
}

prune_backups() {
  local t name n=0 kept=() removed=() kb
  while IFS=$'\t' read -r t name; do
    [[ -n $name ]] || continue
    n=$(( n + 1 ))
    if (( n <= backup_keep )); then
      kept+=("$name")
      continue
    fi
    kb=$(du -sk "$bk_root/$name" 2>/dev/null | awk '{print $1}') || kb=0
    [[ $kb =~ ^[0-9]+$ ]] || kb=0
    if rm -rf -- "${bk_root:?}/$name"; then
      removed+=("$name ($(human "$kb"))")
    else
      echo "warning: could not remove the old backup $bk_root/$name"
    fi
  done < <(marked_backups)
  (( n > 0 )) || return 0
  if (( ${#removed[@]} > 0 )); then
    echo "removed the backup of $(join_and "${removed[@]}"); kept $(join_and "${kept[@]}")"
  else
    echo "kept the backups $(join_and "${kept[@]}") (FINISH_BACKUP_KEEP=$backup_keep)"
  fi
}

remove_tui() {
  local p copy=
  p=$(tui_path)
  [[ -f $p || -L $p ]] || return 0
  [[ -z ${bk_dir:-} || ! -f $bk_dir/conductor-tui ]] || copy="; the backup holds a copy: $bk_dir"
  if rm -f -- "$p"; then
    echo "removed the TUI ($p): it was removed in 0.56.0, and an old one can't open the new database$copy"
  else
    echo "warning: could not remove the TUI at $p; remove it by hand: it was removed in 0.56.0, and an old one can't open the new database"
  fi
}

dry_run_tui() {
  local p
  p=$(tui_path)
  [[ ! -f $p && ! -L $p ]] || echo "[dry-run] would remove the TUI at $p: it was removed in 0.56.0"
}

# runkon_lock REF — the runkon-* crates and versions in Cargo.lock at REF.
runkon_lock() {
  git show "$1:Cargo.lock" 2>/dev/null \
    | awk '/^name = "runkon-/ { n = $3 } /^version = / && n != "" { print n, $3; n = "" }'
}

# dry_trial_note — whether there would be a trial; sets trial for the space estimate, and newer,
# a prediction of whether the new build would migrate the database (#4702).
dry_trial_note() {
  local have latest
  trial=0 newer=0
  if [[ ! -f $bk_db ]]; then
    echo "[dry-run] no database at $bk_db: no migration trial"
    return 0
  fi
  have=$(real_schema_version) || have=
  latest=$({ git show origin/main:conductor-base/src/db_base/migrations.rs 2>/dev/null \
      || git show origin/main:conductor-core/src/db_base/migrations.rs 2>/dev/null \
      || git show origin/main:conductor-core/src/db/migrations.rs 2>/dev/null; } \
    | sed -n -E 's/^pub const LATEST_SCHEMA_VERSION: u32 = ([0-9]+);.*/\1/p') || latest=
  if [[ -z $have || -z $latest ]]; then
    trial=1 newer=1
    echo "[dry-run] prediction: would build conductor $v first, and try its migration on a copy of the database when its schemas differ (the versions can't be read here)"
  elif [[ $have != "$latest" ]]; then
    trial=1 newer=1
    echo "[dry-run] prediction: would build conductor $v first, and try its migration on a copy of the database: conductor schema $have -> $latest"
  elif ! git rev-parse -q --verify "v${bk_dir##*/}^{commit}" >/dev/null \
    || [[ $(runkon_lock "v${bk_dir##*/}") != "$(runkon_lock origin/main)" ]]; then
    trial=1 newer=1
    echo "[dry-run] prediction: would build conductor $v first; the runkon crates may have changed since ${bk_dir##*/}, so the new build decides whether there is a migration trial (conductor schema stays $have)"
  else
    echo "[dry-run] prediction: would build conductor $v first; no migration trial: the schemas stay as they are (conductor schema $have)"
  fi
}

dry_run_backup() {
  local s have need
  if [[ -z $1 ]]; then
    echo "[dry-run] could not read the installed conductor's version: the run would stop before the pause (--no-backup leaves the backup out)"
    return 0
  fi
  backup_init "$1"
  echo "[dry-run] would back up conductor $1 to $bk_dir:"
  for s in "${bk_srcs[@]+"${bk_srcs[@]}"}"; do
    echo "[dry-run]   ${s#*$'\t'} ($(human "$(file_kb "${s#*$'\t'}")"))"
  done
  if [[ -f $bk_db ]]; then
    echo "[dry-run]   $bk_db, through sqlite3's backup ($(human "$bk_db_kb") with its WAL)"
  else
    echo "[dry-run]   no database at $bk_db"
  fi
  bk_kept=0
  if [[ -e $bk_dir || -L $bk_dir ]]; then
    if [[ -d $bk_dir && ! -L $bk_dir ]] && has_mark "$bk_dir"; then
      bk_kept=1
      echo "[dry-run] a backup made by finish.sh is there already: would keep it"
    else
      echo "[dry-run] $bk_dir exists without $bk_mark: would stop before the install"
    fi
  fi
  [[ ! -e $bk_partial ]] || echo "[dry-run] would replace the unfinished $bk_partial"
  dry_trial_note
  need=$(space_need_kb)
  have=$(free_kb "$bk_root")
  if [[ ! $have =~ ^[0-9]+$ ]]; then
    echo "[dry-run] could not read the free space in $bk_root"
  elif (( have < need )); then
    echo "[dry-run] not enough free space in $bk_root: need $(human "$need"), have $(human "$have"); would stop before the install"
  else
    echo "[dry-run] free space in $bk_root: $(human "$have"), the backup needs $(human "$need")"
  fi
  echo "[dry-run] after the install and the database check, would keep the newest $backup_keep backups made by finish.sh"
}
