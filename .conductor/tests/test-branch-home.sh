#!/usr/bin/env bash
# lib-branch-home.sh (#3469): whether a branch build may open the real conductor
# database, gets a copy, or must not run. Uses sqlite3 on scratch databases, and a stub
# conductor for the versions the build supports (#4110).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

command -v sqlite3 > /dev/null 2>&1 || die "sqlite3 is required"

make_home() { scratch_conductor_home "$@"; }

# The branch's build: logs each call, then answers from the checkout's migrations.rs and
# STUB_QUEUE_SCHEMA / STUB_POOL_SCHEMA. STUB_OUTPUT replaces the answer, and STUB_OLD=1
# makes it a conductor without the subcommand.
STUB_DIR=$(scratch_dir)
export STUB_DIR
write_schema_versions_stub "$STUB_DIR/versions"
cat > "$STUB_DIR/conductor" <<'STUB'
#!/usr/bin/env bash
echo "$*" >> "$STUB_DIR/calls"
if [ -n "${STUB_OLD:-}" ]; then
  echo "error: unrecognized subcommand 'schema-versions'" >&2
  exit 2
fi
if [ -n "${STUB_OUTPUT+x}" ]; then printf '%s\n' "$STUB_OUTPUT"; exit 0; fi
exec "$STUB_DIR/versions"
STUB
chmod +x "$STUB_DIR/conductor"
export SMOKE_CONDUCTOR="$STUB_DIR/conductor"

# make_checkout VERSION [CRATE] — a scratch checkout whose migrations.rs, in CRATE (conductor-base
# by default), declares VERSION (no file when VERSION is empty); print its path.
make_checkout() {
  local d crate="${2:-conductor-base}"
  d=$(scratch_dir)
  if [ -n "$1" ]; then
    mkdir -p "$d/$crate/src/db_base"
    printf 'use x;\n\npub const LATEST_SCHEMA_VERSION: u32 = %s;\n' "$1" > "$d/$crate/src/db_base/migrations.rs"
  fi
  echo "$d"
}

# setup HOME CHECKOUT — run branch_home_setup there; STDOUT holds
# "rc|mode|CONDUCTOR_HOME|copy schema|copy marker|copy config" then the note, and
# the copy is left in place for the case to inspect (it is under the scratch tmp).
# STUB_VC, when set, is split into the VC_CONDUCTOR array (arrays can't be exported).
setup() {
  STDOUT=$(cd "$2" && CONDUCTOR_HOME="$1" bash -c '
    source "$SCRIPTS/lib-branch-home.sh"
    [ -z "${STUB_VC:-}" ] || read -ra VC_CONDUCTOR <<< "$STUB_VC"
    branch_home_setup; rc=$?
    v=""; m=""; c=""
    if [ "$BRANCH_HOME_MODE" = copy ]; then
      v=$(sqlite3 "$CONDUCTOR_HOME/conductor.db" "SELECT value FROM _conductor_meta")
      m=$(sqlite3 "$CONDUCTOR_HOME/conductor.db" "SELECT v FROM marker")
      [ -f "$CONDUCTOR_HOME/config.toml" ] && c=config
    fi
    echo "$rc|$BRANCH_HOME_MODE|$CONDUCTOR_HOME|$v|$m|$c"
    echo "$BRANCH_HOME_NOTE"
    echo "$BRANCH_HOME_DIR" > "$CLEANUP_LIST"
  ' 2>&1)
}
# setup_with VAR=VALUE HOME CHECKOUT — setup with one or more stub variables set:
# setup_with "A=1 B=2" HOME CHECKOUT (values without spaces).
setup_with() {
  local kv
  for kv in $1; do export "${kv?}"; done
  setup "$2" "$3"
  for kv in $1; do unset "${kv%%=*}"; done
}
field() { printf '%s\n' "$STDOUT" | head -n 1 | cut -d'|' -f"$1"; }
note() { printf '%s\n' "$STDOUT" | sed -n 2p; }

CLEANUP_LIST=$(scratch_dir)/dirs
export CLEANUP_LIST

case_begin "equal versions use the real home"
home=$(make_home 89)
setup "$home" "$(make_checkout 89)"
assert_eq "0|real|$home" "$(field 1)|$(field 2)|$(field 3)" "rc|mode|home"

case_begin "a branch behind the real database must not run, and says to merge the base"
home=$(make_home 90)
setup "$home" "$(make_checkout 89)"
assert_eq "1|behind|$home" "$(field 1)|$(field 2)|$(field 3)" "rc|mode|home"
case "$(note)" in *"schema 90"*"schema 89"*"merge the base"*) ;; *) fail "note: $(note)" ;; esac

case_begin "a branch ahead gets a copy with the data and config; the real database is untouched"
home=$(make_home 89)
before=$(cksum < "$home/conductor.db")
setup "$home" "$(make_checkout 91)"
assert_eq "0|copy" "$(field 1)|$(field 2)" "rc|mode"
[ "$(field 3)" != "$home" ] || fail "CONDUCTOR_HOME still points at the real home"
assert_eq "89|real-data|config" "$(field 4)|$(field 5)|$(field 6)" "copy schema|marker|config"
assert_eq "$before" "$(cksum < "$home/conductor.db")" "real database bytes"
case "$(note)" in *"copy"*"89 to 91"*) ;; *) fail "note: $(note)" ;; esac
rm -rf "$(cat "$CLEANUP_LIST")"

case_begin "a copy honours CONDUCTOR_DB_PATH and unsets it"
home=$(make_home 89)
STDOUT=$(cd "$(make_checkout 90)" && CONDUCTOR_HOME="$(scratch_dir)" CONDUCTOR_DB_PATH="$home/conductor.db" bash -c '
  source "$SCRIPTS/lib-branch-home.sh"
  branch_home_setup
  echo "$BRANCH_HOME_MODE|${CONDUCTOR_DB_PATH-unset}|$(sqlite3 "$CONDUCTOR_HOME/conductor.db" "SELECT v FROM marker")"
  branch_home_cleanup')
assert_eq "copy|unset|real-data" "$STDOUT" "mode|db path|copy marker"

case_begin "an unreadable database is unknown: don't run"
home=$(scratch_dir)
echo "not a database" > "$home/conductor.db"
setup "$home" "$(make_checkout 89)"
assert_eq "1|unknown|$home" "$(field 1)|$(field 2)|$(field 3)" "rc|mode|home"
case "$(note)" in *"not a database"*) ;; *) fail "note lacks sqlite3's error: $(note)" ;; esac

case_begin "an unparseable migrations.rs is unknown"
home=$(make_home 89)
d=$(make_checkout "")
mkdir -p "$d/conductor-base/src/db_base" && echo "// nothing" > "$d/conductor-base/src/db_base/migrations.rs"
setup "$home" "$d"
assert_eq "1|unknown" "$(field 1)|$(field 2)" "rc|mode"

case_begin "a checkout from before conductor-base, with migrations.rs in conductor-core, still gets a copy (#4709)"
home=$(make_home 89)
setup "$home" "$(make_checkout 90 conductor-core)"
assert_eq "0|copy" "$(field 1)|$(field 2)" "rc|mode"

# --- runkon's schemas (#4110) ---------------------------------------------------------

case_begin "an older runkon-queue schema gets a copy, though conductor's version is equal"
home=$(make_home 89 7 3)
before=$(cksum < "$home/conductor.db")
setup_with "STUB_QUEUE_SCHEMA=8 STUB_POOL_SCHEMA=3" "$home" "$(make_checkout 89)"
assert_eq "0|copy" "$(field 1)|$(field 2)" "rc|mode"
[ "$(field 3)" != "$home" ] || fail "CONDUCTOR_HOME still points at the real home"
assert_eq "real-data" "$(field 5)" "copy marker"
assert_eq "$before" "$(cksum < "$home/conductor.db")" "real database bytes"
case "$(note)" in *"runkon-queue schema 7 to 8"*) ;; *) fail "note: $(note)" ;; esac
case "$(note)" in *"runkon-pool"* | *"conductor schema"*) fail "note names an equal schema: $(note)" ;; esac

case_begin "an older runkon-pool schema gets a copy, though conductor's version is equal"
home=$(make_home 89 8 2)
before=$(cksum < "$home/conductor.db")
setup_with "STUB_QUEUE_SCHEMA=8 STUB_POOL_SCHEMA=3" "$home" "$(make_checkout 89)"
assert_eq "0|copy" "$(field 1)|$(field 2)" "rc|mode"
[ "$(field 3)" != "$home" ] || fail "CONDUCTOR_HOME still points at the real home"
assert_eq "$before" "$(cksum < "$home/conductor.db")" "real database bytes"
case "$(note)" in *"runkon-pool schema 2 to 3"*) ;; *) fail "note: $(note)" ;; esac

case_begin "a runkon schema the database lacks gets a copy"
setup_with "STUB_QUEUE_SCHEMA=8 STUB_POOL_SCHEMA=3" "$(make_home 89 8)" "$(make_checkout 89)"
assert_eq "0|copy" "$(field 1)|$(field 2)" "rc|mode"
case "$(note)" in *"runkon-pool schema none to 3"*) ;; *) fail "note: $(note)" ;; esac

case_begin "a runkon schema newer in the database must not run"
home=$(make_home 89 8 3)
setup_with "STUB_QUEUE_SCHEMA=7 STUB_POOL_SCHEMA=3" "$home" "$(make_checkout 89)"
assert_eq "1|behind|$home" "$(field 1)|$(field 2)|$(field 3)" "queue: rc|mode|home"
case "$(note)" in *"runkon-queue schema 8"*"schema 7"*"merge the base"*) ;; *) fail "note: $(note)" ;; esac
setup_with "STUB_QUEUE_SCHEMA=8 STUB_POOL_SCHEMA=2" "$home" "$(make_checkout 89)"
assert_eq "1|behind|$home" "$(field 1)|$(field 2)|$(field 3)" "pool: rc|mode|home"

case_begin "one schema newer and one older in the database: behind wins"
home=$(make_home 89 8 3)
setup_with "STUB_QUEUE_SCHEMA=7 STUB_POOL_SCHEMA=3" "$home" "$(make_checkout 90)"
assert_eq "1|behind|$home" "$(field 1)|$(field 2)|$(field 3)" "rc|mode|home"

case_begin "every version equal uses the real home; a runkon table the build doesn't know is ignored"
home=$(make_home 89 8 3)
setup_with "STUB_QUEUE_SCHEMA=8 STUB_POOL_SCHEMA=3" "$home" "$(make_checkout 89)"
assert_eq "0|real|$home" "$(field 1)|$(field 2)|$(field 3)" "rc|mode|home"
setup_with "STUB_QUEUE_SCHEMA=8" "$home" "$(make_checkout 89)"
assert_eq "0|real|$home" "$(field 1)|$(field 2)|$(field 3)" "unlisted table: rc|mode|home"

case_begin "a runkon version table that can't be read is unknown"
home=$(make_home 89 8)
sqlite3 "$home/conductor.db" "CREATE TABLE runkon_pool_schema_versions (other TEXT)"
setup_with "STUB_QUEUE_SCHEMA=8 STUB_POOL_SCHEMA=3" "$home" "$(make_checkout 89)"
assert_eq "1|unknown|$home" "$(field 1)|$(field 2)|$(field 3)" "rc|mode|home"
case "$(note)" in *"could not read"*"runkon_pool_schema_versions"*) ;; *) fail "note: $(note)" ;; esac

case_begin "a conductor without schema-versions is unknown, not \"not ahead\""
home=$(make_home 89)
setup_with "STUB_OLD=1" "$home" "$(make_checkout 89)"
assert_eq "1|unknown|$home" "$(field 1)|$(field 2)|$(field 3)" "rc|mode|home"
case "$(note)" in *"could not read"*"unrecognized subcommand"*) ;; *) fail "note: $(note)" ;; esac

# The two answer differently, so the mode tells which one was asked.
vc_raised="env STUB_QUEUE_SCHEMA=8 STUB_POOL_SCHEMA=3 $STUB_DIR/conductor"
smoke_equal="env STUB_QUEUE_SCHEMA=7 STUB_POOL_SCHEMA=3 $STUB_DIR/conductor"

case_begin "without SMOKE_CONDUCTOR, VC_CONDUCTOR is asked for the build's versions"
home=$(make_home 89 7 3)
unset SMOKE_CONDUCTOR
STUB_VC="$vc_raised" setup "$home" "$(make_checkout 89)"
export SMOKE_CONDUCTOR="$STUB_DIR/conductor"
assert_eq "0|copy" "$(field 1)|$(field 2)" "rc|mode"
case "$(note)" in *"runkon-queue schema 7 to 8"*) ;; *) fail "note: $(note)" ;; esac
rm -rf "$(cat "$CLEANUP_LIST")"

case_begin "SMOKE_CONDUCTOR wins over VC_CONDUCTOR"
home=$(make_home 89 7 3)
SMOKE_CONDUCTOR="$smoke_equal" STUB_VC="$vc_raised" setup "$home" "$(make_checkout 89)"
assert_eq "0|real|$home" "$(field 1)|$(field 2)|$(field 3)" "rc|mode|home"

case_begin "an answer that isn't a list of versions is unknown"
home=$(make_home 89)
tab=$(printf '\t')
for out in "" "nonsense" "conductor${tab}_conductor_meta${tab}x" "runkon-queue${tab}runkon_queue_schema_versions${tab}8" \
  "conductor${tab}_conductor_meta${tab}89
runkon-queue${tab}8"; do
  export STUB_OUTPUT="$out"
  setup "$home" "$(make_checkout 89)"
  unset STUB_OUTPUT
  assert_eq "1|unknown|$home" "$(field 1)|$(field 2)|$(field 3)" "rc|mode|home for [$out]"
done

case_begin "no real database, or a checkout that isn't conductor, uses the real home without asking the build"
rm -f "$STUB_DIR/calls"
setup "$(scratch_dir)" "$(make_checkout 90)"
assert_eq "0|real" "$(field 1)|$(field 2)" "no database"
setup "$(make_home 89)" "$(make_checkout "")"
assert_eq "0|real" "$(field 1)|$(field 2)" "no migrations.rs"
[ ! -e "$STUB_DIR/calls" ] || fail "the build was asked: $(cat "$STUB_DIR/calls")"

case_begin "a config.toml that can't be copied is unknown, and the copy is removed"
home=$(make_home 89)
chmod 000 "$home/config.toml"
setup "$home" "$(make_checkout 90)"
chmod 644 "$home/config.toml"
assert_eq "1|unknown|$home" "$(field 1)|$(field 2)|$(field 3)" "rc|mode|home"
case "$(note)" in *"config.toml"*) ;; *) fail "note: $(note)" ;; esac
assert_eq "" "$(cat "$CLEANUP_LIST")" "copy dir left behind"

case_begin "branch_home_cleanup removes the copy"
home=$(make_home 89)
STDOUT=$(cd "$(make_checkout 90)" && CONDUCTOR_HOME="$home" bash -c '
  source "$SCRIPTS/lib-branch-home.sh"
  branch_home_setup; d=$BRANCH_HOME_DIR; branch_home_cleanup
  [ -e "$d" ] && echo left || echo gone')
assert_eq "gone" "$STDOUT" "copy dir"

case_begin "real_schema_version: none without a database, fails on a broken one"
STDOUT=$(CONDUCTOR_HOME="$(scratch_dir)" bash -c 'source "$SCRIPTS/lib-branch-home.sh"; real_schema_version')
assert_eq "none" "$STDOUT" "no database"
home=$(scratch_dir)
echo junk > "$home/conductor.db"
CONDUCTOR_HOME="$home" bash -c 'source "$SCRIPTS/lib-branch-home.sh"; real_schema_version' > /dev/null && fail "expected a failure"

# --- db_copy_out_of_wal (#4813) ---------------------------------------------------------------
# wal_home — a make_home database in WAL mode (header bytes 18 and 19 are 2 2).
wal_home() {
  local h
  h=$(make_home 89)
  sqlite3 "$h/conductor.db" "PRAGMA journal_mode=WAL" > /dev/null || die "sqlite3 failed"
  echo "$h"
}
header_bytes() { od -An -tu1 -j18 -N2 "$1" | xargs; }
# out_of_wal HOME DB [DB_PATH] — db_copy_out_of_wal DB with CONDUCTOR_HOME=HOME and, when given,
# CONDUCTOR_DB_PATH=DB_PATH; STDOUT is its output then "rc=N".
out_of_wal() {
  STDOUT=$(env -u CONDUCTOR_DB_PATH CONDUCTOR_HOME="$1" ${3:+CONDUCTOR_DB_PATH="$3"} bash -c '
    source "$SCRIPTS/lib-branch-home.sh"; db_copy_out_of_wal "$1"; echo "rc=$?"' _ "$2" 2>&1)
}

case_begin "db_copy_out_of_wal takes a WAL copy out of WAL mode"
home=$(wal_home)
copy=$(scratch_dir)/copy.db
cp "$home/conductor.db" "$copy"
assert_eq "2 2" "$(header_bytes "$copy")" "the copy's header before"
out_of_wal "$home" "$copy"
assert_eq "rc=0" "$STDOUT" "output and exit"
assert_eq "1 1" "$(header_bytes "$copy")" "the copy's header after"
assert_eq "real-data" "$(sqlite3 -readonly "$copy" "SELECT v FROM marker" 2>&1)" "a read-only reading of the copy"

case_begin "db_copy_out_of_wal refuses the real database and leaves it unchanged"
home=$(wal_home)
real="$home/conductor.db"
sum=$(cksum < "$real")
link=$(scratch_dir)/link.db
ln -s "$real" "$link"
for path in "$real" "$link" "$home/./conductor.db" "$home//conductor.db"; do
  out_of_wal "$home" "$path"
  case "$STDOUT" in
    "refusing to change the real conductor database ($path)"*"
rc=1") ;;
    *) fail "not refused by the path $path: $STDOUT" ;;
  esac
done
# CONDUCTOR_DB_PATH names the real database, whatever CONDUCTOR_HOME says.
out_of_wal "$(scratch_dir)" "$link" "$real"
case "$STDOUT" in
  "refusing to change the real conductor database"*"rc=1") ;;
  *) fail "not refused with CONDUCTOR_DB_PATH: $STDOUT" ;;
esac
assert_eq "$sum" "$(cksum < "$real")" "the real database's bytes"
assert_eq "2 2" "$(header_bytes "$real")" "the real database's header"

case_begin "db_copy_out_of_wal refuses a missing file and creates none"
home=$(wal_home)
missing=$(scratch_dir)/missing.db
out_of_wal "$home" "$missing"
assert_eq "no database at $missing
rc=1" "$STDOUT" "output and exit"
[ ! -e "$missing" ] || fail "a file was created at $missing"

finish
