#!/usr/bin/env bash
# lib-verify-config.sh: vc_load, which reads .conductor/verify.toml through `conductor
# pipeline verify-config` (#3705), and the bash helpers around it: crate resolution,
# [path_crates], the [commands] checks and the pre-build (#3569). The parser and its rules
# are conductor-verify's pipeline::verify_config, tested there case by case. Scratch repos
# and a stub cargo only; never the real verify.toml. vc_load needs a conductor that has the
# subcommand: run.sh exports one as VERIFY_CONFIG_CONDUCTOR.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.29.0 or later"
REAL_CONDUCTOR="$VERIFY_CONFIG_CONDUCTOR"

STUB_DIR=$(scratch_dir)
export CARGO_STUB_DIR="$STUB_DIR"
mkdir -p "$STUB_DIR/bin"
# A stub `cargo metadata` over the lines "name dir" in $CARGO_STUB_DIR/crates.
cat > "$STUB_DIR/bin/cargo" <<'STUB'
#!/usr/bin/env bash
[ "$1" = metadata ] || exit 0
if [ -f "$CARGO_STUB_DIR/metadata_fail" ]; then
  echo "error: failed to parse manifest" >&2
  exit 101
fi
if [ -f "$CARGO_STUB_DIR/metadata_warn" ]; then
  echo "warning: unused manifest key: package.foo" >&2
fi
jq -R -s --arg root "$PWD" '{workspace_root: $root, packages: (split("\n") | map(select(. != "") | split(" ") | {name: .[0], manifest_path: (if .[1] == "." then $root + "/Cargo.toml" else $root + "/" + .[1] + "/Cargo.toml" end)}))}' < "$CARGO_STUB_DIR/crates"
STUB
chmod +x "$STUB_DIR/bin/cargo"
export PATH="$STUB_DIR/bin:$PATH"

# lc CONFIG_BODY SNIPPET — in a scratch dir holding .conductor/verify.toml (no file when
# CONFIG_BODY is NONE), source the library, run SNIPPET, set STDOUT and EXIT.
lc() {
  local d
  d=$(scratch_dir)
  mkdir -p "$d/.conductor"
  [ "$1" = NONE ] || printf '%s\n' "$1" > "$d/.conductor/verify.toml"
  rm -f "$STUB_DIR/metadata_fail" "$STUB_DIR/metadata_warn"
  printf 'alpha crates/alpha\nbeta crates/beta\nroot .\n' > "$STUB_DIR/crates"
  STDOUT=$(cd "$d" && SCRIPTS="$SCRIPTS" bash -c 'source "$SCRIPTS/lib-verify-config.sh"; '"$2" 2>/dev/null)
  EXIT=$?
}

# dump_vc — every variable vc_load sets, one per line (arrays as [a][b]), for comparing
# with the values the bash parser gave before #3705.
DUMP_VC='dump_vc() {
  local v a
  printf "VC_CONDUCTOR="; for a in "${VC_CONDUCTOR[@]}"; do printf "[%s]" "$a"; done; echo
  printf "VC_CLIPPY_ARGS="; for a in ${VC_CLIPPY_ARGS[@]+"${VC_CLIPPY_ARGS[@]}"}; do printf "[%s]" "$a"; done; echo
  for v in VC_CONFIG_FILE VC_TEMPLATES VC_PREBUILD_COMMAND VC_PREBUILD_CREATES VC_PREBUILD_TOOL \
    VC_PREBUILD_CRATES VC_FEATURES VC_SMOKE_INPUTS VC_PATH_CRATES VC_REVIEW_CODE_EXTENSIONS \
    VC_REVIEW_CODE_EXTENSIONS_SET VC_REVIEW_CODE_NAMES VC_REVIEW_CODE_NAMES_SET VC_REVIEW_DETECT_DIFF \
    VC_REVIEW_CODE_MODE VC_REVIEW_NOT_CODE_EXTENSIONS VC_REVIEW_NOT_CODE_GLOBS \
    VC_REVIEW_INCLUDE_CONDUCTOR VC_CRATES VC_COMMAND_MODE VC_CMD_BUILD VC_CMD_TEST VC_CMD_LINT \
    VC_CMD_FIX _VC_CFG_CRATES _VC_CFG_CRATES_SET VC_ERROR; do
    printf "%s=[%s]\n" "$v" "${!v}"
  done | tr "\t" ">"
}'

# --- vc_load: the same variables as the bash parser gave ---------------------------------
# SAME_* are configs covering every key; SAME_*_VARS is what the awk parser (before #3705)
# set for them.
SAME_FULL=$(cat <<'END_SAME_FULL'
# comment
conductor = "cargo run -q --bin conductor --"   # trailing comment
crates = ["alpha", "beta"]
clippy_args = ["--features", "a b", "--all-features"]
templates = "tpl/"

[prebuild]
command = "cd web && bun run build"
creates = "web/dist"
requires_tool = "bun"
crates = ["beta"]

[features]
alpha = ["f1", "f2"]
"beta" = ["g"]

[smoke_inputs]
analyze-ux = ["repo=x", 'note=a b']

[path_crates]
".conductor/" = ["alpha", "beta"]
"docs"        = ["beta"]

[review]
code_extensions = [
  "swift",   # a comment
  "tar.gz",
]
code_names = []
detect_diff = "full"
END_SAME_FULL
)
SAME_FULL_VARS=$(cat <<'END_SAME_FULL_VARS'
rc=0
VC_CONDUCTOR=[cargo][run][-q][--bin][conductor][--]
VC_CLIPPY_ARGS=[--features][a b][--all-features]
VC_CONFIG_FILE=[.conductor/verify.toml]
VC_TEMPLATES=[tpl]
VC_PREBUILD_COMMAND=[cd web && bun run build]
VC_PREBUILD_CREATES=[web/dist]
VC_PREBUILD_TOOL=[bun]
VC_PREBUILD_CRATES=[beta]
VC_FEATURES=[alpha>f1
alpha>f2
beta>g]
VC_SMOKE_INPUTS=[analyze-ux>repo=x
analyze-ux>note=a b]
VC_PATH_CRATES=[.conductor>alpha
.conductor>beta
docs>beta]
VC_REVIEW_CODE_EXTENSIONS=[swift
tar.gz]
VC_REVIEW_CODE_EXTENSIONS_SET=[1]
VC_REVIEW_CODE_NAMES=[]
VC_REVIEW_CODE_NAMES_SET=[1]
VC_REVIEW_DETECT_DIFF=[full]
VC_REVIEW_CODE_MODE=[listed]
VC_REVIEW_NOT_CODE_EXTENSIONS=[]
VC_REVIEW_NOT_CODE_GLOBS=[]
VC_REVIEW_INCLUDE_CONDUCTOR=[0]
VC_CRATES=[]
VC_COMMAND_MODE=[0]
VC_CMD_BUILD=[]
VC_CMD_TEST=[]
VC_CMD_LINT=[]
VC_CMD_FIX=[]
_VC_CFG_CRATES=[alpha
beta]
_VC_CFG_CRATES_SET=[1]
VC_ERROR=[]
END_SAME_FULL_VARS
)
SAME_CMDS=$(cat <<'END_SAME_CMDS'
conductor = "my-conductor"
templates = "tpl"

[commands]
build = "make build"
test = ["make test", "echo \"a b\" 'q' $HOME"]
lint = ["swiftlint lint || true"]
fix = ["swiftformat ."]

[smoke_inputs]
x = ["k=v"]

[review]
code = "all-except"
include_conductor = true
not_code_extensions = ["md", "png"]
not_code_globs = ["docs/**", "*.xcassets/**"]
END_SAME_CMDS
)
SAME_CMDS_VARS=$(cat <<'END_SAME_CMDS_VARS'
rc=0
VC_CONDUCTOR=[my-conductor]
VC_CLIPPY_ARGS=
VC_CONFIG_FILE=[.conductor/verify.toml]
VC_TEMPLATES=[tpl]
VC_PREBUILD_COMMAND=[]
VC_PREBUILD_CREATES=[]
VC_PREBUILD_TOOL=[]
VC_PREBUILD_CRATES=[]
VC_FEATURES=[]
VC_SMOKE_INPUTS=[x>k=v]
VC_PATH_CRATES=[]
VC_REVIEW_CODE_EXTENSIONS=[]
VC_REVIEW_CODE_EXTENSIONS_SET=[0]
VC_REVIEW_CODE_NAMES=[]
VC_REVIEW_CODE_NAMES_SET=[0]
VC_REVIEW_DETECT_DIFF=[scope]
VC_REVIEW_CODE_MODE=[all-except]
VC_REVIEW_NOT_CODE_EXTENSIONS=[md
png]
VC_REVIEW_NOT_CODE_GLOBS=[docs/**
*.xcassets/**]
VC_REVIEW_INCLUDE_CONDUCTOR=[1]
VC_CRATES=[]
VC_COMMAND_MODE=[1]
VC_CMD_BUILD=[make build]
VC_CMD_TEST=[make test
echo "a b" 'q' $HOME]
VC_CMD_LINT=[swiftlint lint || true]
VC_CMD_FIX=[swiftformat .]
_VC_CFG_CRATES=[]
_VC_CFG_CRATES_SET=[0]
VC_ERROR=[]
END_SAME_CMDS_VARS
)

case_begin "vc_load sets the same variables as the bash parser did: cargo mode, every table"
lc "$SAME_FULL" "$DUMP_VC"'; vc_load; echo "rc=$?"; dump_vc'
assert_eq "$SAME_FULL_VARS" "$STDOUT" "variables"

case_begin "vc_load sets the same variables as the bash parser did: command mode and the deny-list"
lc "$SAME_CMDS" "$DUMP_VC"'; vc_load; echo "rc=$?"; dump_vc'
assert_eq "$SAME_CMDS_VARS" "$STDOUT" "variables"

case_begin "a second vc_load starts from the defaults"
lc "$SAME_CMDS" 'vc_load; printf "templates = \"t2\"\n" > .conductor/verify.toml; vc_load
echo "rc=$? mode=$VC_COMMAND_MODE cmd=${VC_CONDUCTOR[*]} tpl=$VC_TEMPLATES ex=[$VC_REVIEW_NOT_CODE_EXTENSIONS]"'
assert_eq "rc=0 mode=0 cmd=conductor tpl=t2 ex=[]" "$STDOUT" "reset"

# --- vc_load: errors and the parser command --------------------------------------------

case_begin "a config error: rc 1, the subcommand's file:line message, and only defaults"
lc 'crates = ["alpha"]
verbose = "yes"' 'vc_load; echo "rc=$?"; echo "$VC_ERROR"; echo "file=[$VC_CONFIG_FILE] set=$_VC_CFG_CRATES_SET cmd=${VC_CONDUCTOR[*]}"'
assert_eq "rc=1
.conductor/verify.toml:2: unknown key \`verbose\`
file=[] set=0 cmd=conductor" "$STDOUT" "error"

case_begin "a config error fails the calling script with the subcommand's message"
d=$(scratch_dir)
mkdir -p "$d/.conductor"
printf '[review]\ncode_extensions = swift\n' > "$d/.conductor/verify.toml"
cd "$d" || die "cd $d"
run_script smoke-workflows.sh
cd / || die "cd /"
assert_exit 1
assert_stderr_contains "smoke-workflows.sh: .conductor/verify.toml:2: "

case_begin "VERIFY_CONFIG selects the file, which the values and errors name"
lc NONE 'printf "templates = \"x/\"\n" > other.toml; VERIFY_CONFIG=other.toml; vc_load; echo "rc=$? file=$VC_CONFIG_FILE tpl=$VC_TEMPLATES"
printf "templates = x\n" > bad.toml; VERIFY_CONFIG=bad.toml; vc_load; echo "rc=$? $VC_ERROR"'
case "$STDOUT" in
  "rc=0 file=other.toml tpl=x
rc=1 bad.toml:1: "*) ;;
  *) fail "got: $STDOUT" ;;
esac

case_begin "no file needs no conductor"
lc NONE 'VERIFY_CONFIG_CONDUCTOR=/nonexistent/conductor; vc_load; echo "rc=$? cmd=${VC_CONDUCTOR[*]} file=[$VC_CONFIG_FILE] err=[$VC_ERROR]"'
assert_eq "rc=0 cmd=conductor file=[] err=[]" "$STDOUT" "no file"

# Stub parsers: old-conductor is a conductor without the subcommand (clap's message, exit
# 2); log-conductor logs its arguments and prints settings; silent-conductor prints nothing.
cat > "$STUB_DIR/bin/old-conductor" <<'STUB'
#!/usr/bin/env bash
echo "error: unrecognized subcommand 'verify-config'" >&2
echo "Usage: conductor pipeline <COMMAND>" >&2
exit 2
STUB
cat > "$STUB_DIR/bin/log-conductor" <<'STUB'
#!/usr/bin/env bash
echo "$(basename "$0") $*" >> "$CARGO_STUB_DIR/parser_calls"
echo "VC_CONFIG_FILE='x'"
echo "VC_TEMPLATES='from-stub'"
STUB
cat > "$STUB_DIR/bin/silent-conductor" <<'STUB'
#!/usr/bin/env bash
exit 0
STUB
chmod +x "$STUB_DIR/bin/old-conductor" "$STUB_DIR/bin/log-conductor" "$STUB_DIR/bin/silent-conductor"
cp "$STUB_DIR/bin/log-conductor" "$STUB_DIR/bin/conductor"

case_begin "an old conductor without the subcommand fails with a clear message, not empty values"
lc 'templates = "tpl"' 'VERIFY_CONFIG_CONDUCTOR=old-conductor; vc_load; echo "rc=$? tpl=[$VC_TEMPLATES] file=[$VC_CONFIG_FILE]"; echo "$VC_ERROR"'
case "$STDOUT" in
  "rc=1 tpl=[] file=[]
.conductor/verify.toml: \`old-conductor\` has no \`pipeline verify-config\` (conductor older than 0.29.0)"*) ;;
  *) fail "got: $STDOUT" ;;
esac

case_begin "an old installed conductor falls back to VERIFY_CONFIG_CONDUCTOR_FALLBACK binaries"
mkdir -p "$STUB_DIR/oldbin"
cp "$STUB_DIR/bin/old-conductor" "$STUB_DIR/oldbin/conductor"
lc 'templates = "tpl/"' 'unset VERIFY_CONFIG_CONDUCTOR; PATH="'"$STUB_DIR"'/oldbin:$PATH"
VERIFY_CONFIG_CONDUCTOR_FALLBACK="/nonexistent/conductor '"$REAL_CONDUCTOR"'"; vc_load; echo "rc=$? tpl=[$VC_TEMPLATES]"'
assert_eq "rc=0 tpl=[tpl]" "$STDOUT" "the fallback binary parses"
lc 'templates = "tpl/"' 'unset VERIFY_CONFIG_CONDUCTOR; PATH="'"$STUB_DIR"'/oldbin:$PATH"
VERIFY_CONFIG_CONDUCTOR_FALLBACK=""; vc_load; echo "rc=$?"; echo "$VC_ERROR"'
case "$STDOUT" in
  "rc=1
"*"conductor older than 0.29.0"*) ;;
  *) fail "an empty fallback list disables it; got: $STDOUT" ;;
esac

# An old installed conductor, and working checkout builds in both places cargo puts them.
CHECKOUT_BUILDS='unset VERIFY_CONFIG_CONDUCTOR VERIFY_CONFIG_CONDUCTOR_FALLBACK CARGO_TARGET_DIR
PATH="$CARGO_STUB_DIR/oldbin:$PATH"; rm -f "$CARGO_STUB_DIR/parser_calls"
mkdir -p shared-target/debug target/debug
cp "$CARGO_STUB_DIR/bin/log-conductor" shared-target/debug/conductor
cp "$CARGO_STUB_DIR/bin/log-conductor" target/debug/conductor
'

case_begin "with VERIFY_CONFIG_CONDUCTOR_FALLBACK unset, no checkout build runs"
for target_dir in 'export CARGO_TARGET_DIR="$PWD/shared-target"' 'unset CARGO_TARGET_DIR'; do
  lc 'templates = "tpl/"' "$CHECKOUT_BUILDS$target_dir"'
vc_load; echo "rc=$? tpl=[$VC_TEMPLATES]"
[ -e "$CARGO_STUB_DIR/parser_calls" ] && echo "checkout build run" || echo "no checkout build run"
echo "$VC_ERROR"'
  case "$STDOUT" in
    "rc=1 tpl=[]
no checkout build run
"*"conductor older than 0.29.0"*"./install-cli.sh"*) ;;
    *) fail "$target_dir: got: $STDOUT" ;;
  esac
done

case_begin "an explicit VERIFY_CONFIG_CONDUCTOR_FALLBACK runs a checkout build, in list order"
lc 'templates = "tpl/"' "$CHECKOUT_BUILDS"'VERIFY_CONFIG_CONDUCTOR_FALLBACK="target/debug/conductor"
vc_load; echo "rc=$? tpl=[$VC_TEMPLATES]"; cat "$CARGO_STUB_DIR/parser_calls"'
assert_eq "rc=0 tpl=[from-stub]
conductor pipeline verify-config --file .conductor/verify.toml --format sh" "$STDOUT" "a relative path"
lc 'templates = "tpl/"' "$CHECKOUT_BUILDS"'VERIFY_CONFIG_CONDUCTOR_FALLBACK="$CARGO_STUB_DIR/bin/old-conductor $CARGO_STUB_DIR/bin/log-conductor target/debug/conductor"
vc_load; echo "rc=$? tpl=[$VC_TEMPLATES]"; cat "$CARGO_STUB_DIR/parser_calls"'
assert_eq "rc=0 tpl=[from-stub]
log-conductor pipeline verify-config --file .conductor/verify.toml --format sh" "$STDOUT" "past an old binary, stopping at the first that succeeds"

case_begin "a parser command that isn't found fails with a clear message"
lc 'templates = "tpl"' 'VERIFY_CONFIG_CONDUCTOR=/nonexistent/conductor; vc_load; echo "rc=$? tpl=[$VC_TEMPLATES]"; echo "$VC_ERROR"'
case "$STDOUT" in
  "rc=1 tpl=[]
.conductor/verify.toml: \`/nonexistent/conductor\` could not be run (exit 127)"*"0.29.0"*) ;;
  *) fail "got: $STDOUT" ;;
esac

case_begin "a parser that prints no settings is an error"
lc 'templates = "tpl"' 'VERIFY_CONFIG_CONDUCTOR=silent-conductor; vc_load; echo "rc=$? $VC_ERROR"'
assert_eq "rc=1 .conductor/verify.toml: \`silent-conductor pipeline verify-config\` printed no settings" "$STDOUT" "silent"

case_begin "the parser command: VERIFY_CONFIG_CONDUCTOR, else conductor; never the file's own conductor key"
lc 'conductor = "log-conductor --flag"
templates = "tpl"' 'rm -f "$CARGO_STUB_DIR/parser_calls"
unset VERIFY_CONFIG_CONDUCTOR; vc_load; echo "rc=$? cmd=${VC_CONDUCTOR[*]}"; [ -e "$CARGO_STUB_DIR/parser_calls" ] && cat "$CARGO_STUB_DIR/parser_calls"'
assert_eq "rc=0 cmd=conductor
conductor pipeline verify-config --file .conductor/verify.toml --format sh" "$STDOUT" "the file's conductor key is not run to parse it"
lc "conductor = 'log-conductor'" 'rm -f "$CARGO_STUB_DIR/parser_calls"
VERIFY_CONFIG_CONDUCTOR="'"$REAL_CONDUCTOR"'"; vc_load; echo "rc=$? cmd=${VC_CONDUCTOR[*]} tpl=[$VC_TEMPLATES]"; [ -e "$CARGO_STUB_DIR/parser_calls" ] || echo "stub not run"'
assert_eq "rc=0 cmd=log-conductor tpl=[]
stub not run" "$STDOUT" "the override wins"

FULL='# comment
conductor = "cargo run -q --bin conductor --"   # trailing comment
crates = ["alpha", "beta"]
templates = "tpl/"

[prebuild]
command = "cd web && bun run build"
creates = "web/dist"
requires_tool = "bun"
crates = ["beta"]

[features]
alpha = ["f1", "f2"]
"beta" = ["g"]

[smoke_inputs]
analyze-ux = ["repo=x", '"'"'note=a b'"'"']'

case_begin "the full example parses into every variable"
lc "$FULL" 'vc_load || { echo "ERR $VC_ERROR"; exit 1; }; vc_resolve_crates || { echo "ERR $VC_ERROR"; exit 1; }
echo "cmd=${VC_CONDUCTOR[*]} n=${#VC_CONDUCTOR[@]}"; echo "tpl=$VC_TEMPLATES"
echo "pre=$VC_PREBUILD_COMMAND|$VC_PREBUILD_CREATES|$VC_PREBUILD_TOOL|$VC_PREBUILD_CRATES"
echo "crates=$(printf "%s" "$VC_CRATES" | tr "\t\n" ":,")"
echo "alpha=$(vc_features alpha)"; echo "beta=$(vc_features beta)"; echo "root=$(vc_features root)"
echo "ux=$(vc_smoke_inputs analyze-ux | paste -sd, -)"; echo "none=$(vc_smoke_inputs other)"'
assert_exit 0
assert_eq "cmd=cargo run -q --bin conductor -- n=6
tpl=tpl
pre=cd web && bun run build|web/dist|bun|beta
crates=alpha:crates/alpha,beta:crates/beta
alpha=--features f1,f2
beta=--features g
root=
ux=repo=x,note=a b
none=" "$STDOUT" "parsed values"

case_begin "no file: the installed conductor, no templates, crates from cargo metadata"
lc NONE 'vc_load && vc_resolve_crates; echo "cmd=${VC_CONDUCTOR[*]} tpl=[$VC_TEMPLATES] file=[$VC_CONFIG_FILE] pre=[$VC_PREBUILD_COMMAND]"; printf "%s\n" "$VC_CRATES" | tr "\t" ":"'
assert_eq "cmd=conductor tpl=[] file=[] pre=[]
alpha:crates/alpha
beta:crates/beta
root:." "$STDOUT" "defaults"

case_begin "crates in config order, dirs from metadata even when they differ from names"
lc 'crates = ["beta", "alpha"]' 'vc_load && vc_resolve_crates; printf "%s\n" "$VC_CRATES" | tr "\t" ":"'
assert_eq "beta:crates/beta
alpha:crates/alpha" "$STDOUT" "order and dirs"

case_begin "a cargo warning on stderr with valid JSON on stdout still resolves, no error"
lc 'crates = ["beta", "alpha"]' 'touch "$CARGO_STUB_DIR/metadata_warn"; vc_load; vc_resolve_crates; echo "rc=$? err=[$VC_ERROR]"; printf "%s\n" "$VC_CRATES" | tr "\t" ":"'
assert_eq "rc=0 err=[]
beta:crates/beta
alpha:crates/alpha" "$STDOUT" "warn with crates list"
lc NONE 'touch "$CARGO_STUB_DIR/metadata_warn"; vc_load; vc_resolve_crates; echo "rc=$? err=[$VC_ERROR]"; printf "%s\n" "$VC_CRATES" | tr "\t" ":"'
assert_eq "rc=0 err=[]
alpha:crates/alpha
beta:crates/beta
root:." "$STDOUT" "warn without crates list"

case_begin "vc_crate_of: the longest directory prefix wins and a root package takes the rest"
lc NONE 'vc_load && vc_resolve_crates
for p in crates/alpha/src/x.rs crates/alphabet/x.rs crates/beta/Cargo.toml src/main.rs Cargo.toml; do echo "$p=$(vc_crate_of "$p")"; done'
assert_eq "crates/alpha/src/x.rs=alpha
crates/alphabet/x.rs=root
crates/beta/Cargo.toml=beta
src/main.rs=root
Cargo.toml=root" "$STDOUT" "crate_of"

case_begin "vc_crate_of: nothing matches without a root package"
lc 'crates = ["alpha"]' 'vc_load && vc_resolve_crates; echo "[$(vc_crate_of docs/x.md)] [$(vc_crate_of crates/alpha/x.rs)]"'
assert_eq "[] [alpha]" "$STDOUT" "crate_of"

case_begin "an empty crates array checks no crates"
lc 'crates = []' 'vc_load && vc_resolve_crates; echo "rc=$? crates=[$VC_CRATES]"'
assert_eq "rc=0 crates=[]" "$STDOUT" "empty crates"

# --- crate resolution -----------------------------------------------------------------

case_begin "a configured crate that is not a member is an error naming the members"
lc 'crates = ["alpha", "nope"]' 'vc_load; vc_resolve_crates; echo "rc=$?"; echo "$VC_ERROR"'
case "$STDOUT" in
  "rc=1
"*"crate \`nope\` is not a workspace member"*"alpha beta root"*) ;;
  *) fail "got: $STDOUT" ;;
esac

case_begin "cargo metadata failing without a crates list is an error"
lc NONE 'touch "$CARGO_STUB_DIR/metadata_fail"; vc_load; vc_resolve_crates; echo "rc=$?"; echo "$VC_ERROR"'
case "$STDOUT" in
  "rc=1
cargo metadata failed"*"failed to parse manifest"*) ;;
  *) fail "got: $STDOUT" ;;
esac

case_begin "cargo metadata failing with a crates list uses dir = name"
lc 'crates = ["alpha"]' 'touch "$CARGO_STUB_DIR/metadata_fail"; vc_load; vc_resolve_crates; echo "rc=$?"; printf "%s\n" "$VC_CRATES" | tr "\t" ":"'
assert_eq "rc=0
alpha:alpha" "$STDOUT" "fallback"

case_begin "vc_load alone never runs cargo"
lc NONE 'touch "$CARGO_STUB_DIR/metadata_fail"; vc_load; echo "rc=$?"'
assert_eq "rc=0" "$STDOUT" "vc_load"

# --- [path_crates] (#3607) ----------------------------------------------------------------

PC='[path_crates]
".conductor/" = ["alpha", "beta"]
"docs"        = ["beta"]
"Makefile"    = ["alpha"]'

case_begin "path_crates: vc_path_crates_of matches the path or anything under it"
lc "$PC" 'vc_load && vc_resolve_crates
for p in .conductor/workflows/verify.wf .conductor docs/a/b.md docsx/a.md .conductorx/a Makefile Makefile.in src/main.rs; do echo "$p=$(vc_path_crates_of "$p" | paste -sd, -)"; done'
assert_eq ".conductor/workflows/verify.wf=alpha,beta
.conductor=alpha,beta
docs/a/b.md=beta
docsx/a.md=
.conductorx/a=
Makefile=alpha
Makefile.in=
src/main.rs=" "$STDOUT" "path_crates_of"

case_begin "path_crates: two keys matching one file give both crate lists"
lc '[path_crates]
"a/" = ["alpha"]
"a/b/" = ["beta"]' 'vc_load && vc_resolve_crates; vc_path_crates_of a/b/c.txt | paste -sd, -'
assert_eq "alpha,beta" "$STDOUT" "both"

case_begin "path_crates: without the table nothing is mapped and the crates are unchanged"
lc NONE 'vc_load && vc_resolve_crates; echo "[$VC_PATH_CRATES] [$(vc_path_crates_of .conductor/x)]"; vc_crate_names | paste -sd, -'
assert_eq "[] []
alpha,beta,root" "$STDOUT" "no table"
lc 'crates = ["alpha"]' 'vc_load && vc_resolve_crates; echo "rc=$? [$VC_PATH_CRATES]"; vc_crate_names | paste -sd, -'
assert_eq "rc=0 []
alpha" "$STDOUT" "crates list only"

case_begin "path_crates: a crate that is not a workspace member is an error naming the file and crate"
lc '[path_crates]
"docs/" = ["nope"]' 'vc_load; vc_resolve_crates; echo "rc=$?"; echo "$VC_ERROR"'
case "$STDOUT" in
  "rc=1
.conductor/verify.toml: [path_crates] \"docs\" lists \`nope\`, which is not a checked crate"*"alpha beta root"*) ;;
  *) fail "got: $STDOUT" ;;
esac

case_begin "path_crates: with a crates list, vc_load rejects a crate it leaves out, at its line"
lc 'crates = ["alpha"]

[path_crates]
"docs/" = ["beta"]' 'vc_load; echo "rc=$?"; echo "$VC_ERROR"'
assert_eq "rc=1
.conductor/verify.toml:4: [path_crates] \"docs\" lists \`beta\`, which is not a checked crate (checked: alpha)" "$STDOUT" "load-time check"

case_begin "path_crates: vc_load alone does not check membership without a crates list"
lc '[path_crates]
"docs/" = ["nope"]' 'vc_load; echo "rc=$?"'
assert_eq "rc=0" "$STDOUT" "vc_load"

# --- [commands] (#3625) ----------------------------------------------------------------

CMDS='conductor = "my-conductor"
templates = "tpl"

[commands]
build = "make build"
test = ["make test", '"'"'echo "a b"'"'"']
lint = ["swiftlint lint || true"]
fix = ["swiftformat ."]

[smoke_inputs]
x = ["k=v"]'

case_begin "commands: the table parses into command mode and the VC_CMD_* variables"
lc "$CMDS" 'vc_load || { echo "ERR $VC_ERROR"; exit 1; }; vc_command_mode && echo "mode=on"
echo "build=$VC_CMD_BUILD"; echo "test=$(printf "%s" "$VC_CMD_TEST" | paste -sd"|" -)"
echo "lint=$VC_CMD_LINT"; echo "fix=$VC_CMD_FIX"; echo "cmd=${VC_CONDUCTOR[*]} tpl=$VC_TEMPLATES"
vc_cmd_checks test | tr "\t" ">"'
assert_exit 0
assert_eq 'mode=on
build=make build
test=make test|echo "a b"
lint=swiftlint lint || true
fix=swiftformat .
cmd=my-conductor tpl=tpl
test: make test>make test
test: echo "a b">echo "a b"' "$STDOUT" "parsed commands"

case_begin "commands: an empty [commands] table is command mode with no commands"
lc '[commands]' 'vc_load; echo "rc=$? mode=$VC_COMMAND_MODE build=[$VC_CMD_BUILD] test=[$VC_CMD_TEST] lint=[$VC_CMD_LINT] fix=[$VC_CMD_FIX] checks=[$(vc_cmd_checks lint)]"'
assert_eq "rc=0 mode=1 build=[] test=[] lint=[] fix=[] checks=[]" "$STDOUT" "empty table"

case_begin "commands: vc_resolve_crates runs no cargo and sets no crates"
lc '[commands]
test = ["true"]' 'touch "$CARGO_STUB_DIR/metadata_fail"; vc_load; vc_resolve_crates; echo "rc=$? crates=[$VC_CRATES]"'
assert_eq "rc=0 crates=[]" "$STDOUT" "no cargo metadata"

case_begin "commands: long labels are cut to 60 characters and duplicates numbered"
long="xcodebuild test -scheme App -destination platform=iOS-Simulator,name=iPhone-16 -only-testing:A"
lc "[commands]
test = [\"$long\", \"${long}B\", \"make\", \"make\"]" 'vc_load; vc_cmd_checks test | cut -f1'
expected_base="test: $(printf '%s' "$long" | cut -c1-59)…"
assert_eq "$expected_base
$expected_base (2)
test: make
test: make (2)" "$STDOUT" "labels"

# --- [[test_when]] (#3785) -------------------------------------------------------------

case_begin "test_when: a valid entry loads in cargo mode and sets no command mode"
lc '[[test_when]]
paths = ["ui/**"]
run = "make ui"
repeat = 3' 'vc_load; echo "rc=$? mode=$VC_COMMAND_MODE"'
assert_eq "rc=0 mode=0" "$STDOUT" "test_when"

case_begin "test_when: repeat = 0 is a config error at its line"
lc '[[test_when]]
paths = ["ui/**"]
run = "make ui"
repeat = 0' 'vc_load; echo "rc=$?"; echo "$VC_ERROR"'
assert_eq "rc=1
.conductor/verify.toml:4: \`repeat\` must be a whole number from 1 to 100 (unquoted)" "$STDOUT" "error"

case_begin "test_when: run_early loads with stage = device (#4470)"
lc '[[test_when]]
paths = ["ui/**"]
stage = "device"
run = "make ui"
run_early = "make ui-smoke"' 'vc_load; echo "rc=$?"'
assert_eq "rc=0" "$STDOUT" "run_early"

case_begin "test_when: run_early without stage = device is a config error at its line (#4470)"
lc '[[test_when]]
paths = ["ui/**"]
run = "make ui"
run_early = "make ui-smoke"' 'vc_load; echo "rc=$?"; echo "$VC_ERROR"'
assert_eq "rc=1
.conductor/verify.toml:4: [[test_when]] \`run_early\` needs \`stage = \"device\"\`: only the device stage runs an early check" "$STDOUT" "error"

# --- the pre-build ---------------------------------------------------------------------

PRE='[prebuild]
command = "touch built-marker; echo ran"
creates = "out/dist"
crates = ["beta"]'

case_begin "vc_prebuild_missing: only the listed crate, only while the output is missing"
lc "$PRE" 'vc_load
vc_prebuild_missing beta && echo "beta missing"; vc_prebuild_missing alpha || echo "alpha not gated"
mkdir -p out/dist; vc_prebuild_missing beta || echo "beta present"'
assert_eq "beta missing
alpha not gated
beta present" "$STDOUT" "gating"

case_begin "vc_run_prebuild runs when the output is missing and not when it exists"
lc "$PRE" 'vc_load; vc_run_prebuild; [ -f built-marker ] && echo "ran once"; rm built-marker; mkdir -p out/dist; vc_run_prebuild; [ -f built-marker ] || echo "skipped when present"'
assert_eq "ran
ran once
skipped when present" "$STDOUT" "prebuild"

case_begin "vc_run_prebuild skips when the required tool is missing, and never fails the caller"
lc "[prebuild]
command = \"touch built-marker\"
creates = \"out/dist\"
requires_tool = \"no-such-tool-xyz\"" 'vc_load; vc_run_prebuild; echo "rc=$?"; [ -f built-marker ] || echo "skipped"'
assert_eq "rc=0
skipped" "$STDOUT" "tool"
lc '[prebuild]
command = "exit 3"
creates = "out/dist"' 'vc_load; vc_run_prebuild >/dev/null; echo "rc=$?"'
assert_eq "rc=0" "$STDOUT" "failing prebuild"

# --- vc_fix_checks: the commands fix-verify may run (#3990) -------------------------------

case_begin "vc_fix_checks: command mode lists the build, each lint and each test command"
lc '[commands]
build = "make build"
test = ["make test"]
lint = ["swiftlint lint", "swiftformat . --lint"]
fix = ["swiftformat ."]' 'vc_load || { echo "ERR $VC_ERROR"; exit 1; }; vc_fix_checks; echo "rc=$? on=$VC_FIX_RUN_CHECKS"'
assert_eq "- Compile error: \`make build\`
- Lint error: \`swiftlint lint\` (limit it to the changed files where the tool allows it)
- Lint error: \`swiftformat . --lint\` (limit it to the changed files where the tool allows it)
- Failing test: \`make test\`, narrowed to that one test (skip it when the runner can't select one)
rc=0 on=1" "$STDOUT" "command mode"

case_begin "vc_fix_checks: command mode without build or lint lists only the tests"
lc '[commands]
test = ["npm test"]' 'vc_load; vc_fix_checks'
assert_eq "- Failing test: \`npm test\`, narrowed to that one test (skip it when the runner can't select one)" "$STDOUT" "tests only"
lc '[commands]' 'vc_load; echo "[$(vc_fix_checks)]"'
assert_eq "[]" "$STDOUT" "no commands"

case_begin "vc_fix_checks: cargo mode lists verify's build, clippy and nextest commands with features"
lc 'clippy_args = ["--all-features", "a b"]

[features]
alpha = ["x", "y"]
beta = ["z"]' 'vc_load || { echo "ERR $VC_ERROR"; exit 1; }; vc_fix_checks'
assert_eq "- Compile error: \`cargo build\`
- Clippy error: \`cargo clippy -p <crate> --all-targets --all-features a\\ b -- -D warnings\`, for the crate the error is in
- Failing test: \`cargo nextest run -p <crate> <features> <test name>\`, with \`<features>\` the crate's line below (none when it has no line)
  - alpha: \`--features x,y\`
  - beta: \`--features z\`" "$STDOUT" "cargo mode"

case_begin "vc_fix_checks: cargo mode without a file is the plain cargo commands"
lc NONE 'vc_load; vc_fix_checks; echo "on=$VC_FIX_RUN_CHECKS"'
assert_eq "- Compile error: \`cargo build\`
- Clippy error: \`cargo clippy -p <crate> --all-targets -- -D warnings\`, for the crate the error is in
- Failing test: \`cargo nextest run -p <crate> <features> <test name>\`, with \`<features>\` the crate's line below (none when it has no line)
on=1" "$STDOUT" "no file"

case_begin "vc_fix_checks: [fix] run_checks = false lists nothing, in either mode"
lc '[commands]
build = "make"
lint = ["swiftlint"]

[fix]
run_checks = false' 'vc_load; echo "rc=$? on=$VC_FIX_RUN_CHECKS [$(vc_fix_checks)]"'
assert_eq "rc=0 on=0 []" "$STDOUT" "command mode off"
lc 'crates = ["alpha"]

[fix]
run_checks = false' 'vc_load; echo "rc=$? on=$VC_FIX_RUN_CHECKS [$(vc_fix_checks)]"'
assert_eq "rc=0 on=0 []" "$STDOUT" "cargo mode off"
lc '[fix]
run_checks = true' 'vc_load; echo "rc=$? on=$VC_FIX_RUN_CHECKS"; vc_fix_checks | head -n 1'
assert_eq "rc=0 on=1
- Compile error: \`cargo build\`" "$STDOUT" "explicitly on"

case_begin "vc_fix_checks: a quoted run_checks is a config error naming the line"
lc '[fix]
run_checks = "no"' 'vc_load; echo "rc=$?"; echo "$VC_ERROR"'
assert_eq "rc=1
.conductor/verify.toml:2: \`run_checks\` must be true or false (unquoted)" "$STDOUT" "bad value"

case_begin "vc_load: [[test_pattern]] sets VC_TEST_PATTERNS; a pattern without a group is an error (#3986)"
lc "[[test_pattern]]
paths = [\"**/*.kt\", \"android/\"]
pattern = '@Test\s+fun\s+(\w+)'" 'vc_load; echo "rc=$?"; printf "%s\n" "$VC_TEST_PATTERNS" | tr "\t" ">"'
assert_eq 'rc=0
**/*.kt>@Test\s+fun\s+(\w+)
android/>@Test\s+fun\s+(\w+)' "$STDOUT" "patterns"
lc "[[test_pattern]]
paths = [\"**/*.kt\"]
pattern = 'fun \w+'" 'vc_load; echo "rc=$?"; echo "$VC_ERROR"'
assert_eq 'rc=1
.conductor/verify.toml:3: [[test_pattern]] `pattern` needs a capture group, the test name: (...)' "$STDOUT" "no group"


# --- [acceptance] probe_copy (#4194) ------------------------------------------------------

case_begin "vc_load: [acceptance] probe_copy sets VC_ACCEPTANCE_PROBE_COPY, in either mode"
lc '[acceptance]
probe_copy = ["target", "build/DerivedData/"]' 'vc_load; echo "rc=$?"; printf "[%s]\n" "$VC_ACCEPTANCE_PROBE_COPY"'
assert_eq "rc=0
[target
build/DerivedData]" "$STDOUT" "cargo mode"
lc '[commands]
build = "make"

[acceptance]
probe_copy = ["DerivedData"]' 'vc_load; echo "rc=$? mode=$VC_COMMAND_MODE [$VC_ACCEPTANCE_PROBE_COPY]"'
assert_eq "rc=0 mode=1 [DerivedData]" "$STDOUT" "command mode"

case_begin "vc_load: without [acceptance] VC_ACCEPTANCE_PROBE_COPY is empty"
lc 'crates = ["alpha"]' 'vc_load; echo "rc=$? [$VC_ACCEPTANCE_PROBE_COPY]"'
assert_eq "rc=0 []" "$STDOUT" "no table"
lc NONE 'VC_ACCEPTANCE_PROBE_COPY=stale; vc_load; echo "rc=$? [$VC_ACCEPTANCE_PROBE_COPY]"'
assert_eq "rc=0 []" "$STDOUT" "no file resets it"

case_begin "vc_load: a malformed probe_copy is a config error naming the line"
lc '[acceptance]
probe_copy = "target"' 'vc_load; echo "rc=$?"; echo "$VC_ERROR"; echo "[$VC_ACCEPTANCE_PROBE_COPY]"'
assert_eq 'rc=1
.conductor/verify.toml:2: `probe_copy` must be an array of strings, like ["a", "b"]
[]' "$STDOUT" "not an array"
lc '[acceptance]
probe_copy = [
  "target",
  "../elsewhere",
]' 'vc_load; echo "rc=$?"; echo "$VC_ERROR"'
assert_eq 'rc=1
.conductor/verify.toml:4: probe_copy entries are paths relative to the repo root (no .., globs or .git), got `../elsewhere`' "$STDOUT" "dot-dot"
lc '[acceptance]
probe_env = { CARGO_TARGET_DIR = "target" }' 'vc_load; echo "rc=$?"; echo "$VC_ERROR"'
assert_eq 'rc=1
.conductor/verify.toml:2: unknown key `probe_env` in [acceptance]' "$STDOUT" "unknown key"

# --- after_review (#4367) -------------------------------------------------------------------
CI_RAN='mkdir -p .github/workflows; printf "jobs:\n  a:\n    steps:\n      - name: \"ran: cargo fmt\"\n        run: echo\n" > .github/workflows/ci.yml; '

case_begin "after_review: full by default, quick when the file says so and CI says what it ran"
lc NONE 'VC_AFTER_REVIEW=stale; vc_load; echo "rc=$? $VC_AFTER_REVIEW"; vc_after_review_quick t && echo quick'
assert_eq "rc=0 full" "$STDOUT" "no file"
lc 'crates = ["alpha"]' 'vc_load; echo "rc=$? $VC_AFTER_REVIEW"; vc_after_review_quick t && echo quick'
assert_eq "rc=0 full" "$STDOUT" "no key"
lc 'after_review = "quick"' "$CI_RAN"'vc_load; echo "rc=$? $VC_AFTER_REVIEW"; vc_after_review_quick t && echo quick'
assert_eq "rc=0 quick
quick" "$STDOUT" "quick"

case_begin "after_review = quick is refused where CI can't run the tests instead"
lc 'after_review = "quick"' 'vc_load; echo "rc=$?"; echo "$VC_ERROR"'
case "$STDOUT" in "rc=1"*"after_review"*"ran: "*) ;; *) fail "no workflow: $STDOUT" ;; esac
lc 'after_review = "quick"' 'mkdir -p .github/workflows; printf "jobs:\n  a:\n    steps:\n      # name: \"ran: cargo fmt\"\n      - run: echo\n" > .github/workflows/ci.yml; vc_load; echo "rc=$?"; echo "$VC_ERROR"'
case "$STDOUT" in "rc=1"*"after_review"*"ran: "*) ;; *) fail "a comment only: $STDOUT" ;; esac
lc 'after_review = "quick"' "$CI_RAN"'printf "[ci]\npr_checks = false\n" > .conductor/pipeline.toml; vc_load; echo "rc=$?"; echo "$VC_ERROR"'
case "$STDOUT" in "rc=1"*"runs_on_prs = false"*) ;; *) fail "no PR checks: $STDOUT" ;; esac
lc 'after_review = "never"' 'vc_load; echo "rc=$?"; echo "$VC_ERROR"'
case "$STDOUT" in "rc=1"*"verify.toml:1: after_review must be"*) ;; *) fail "a bad value: $STDOUT" ;; esac

case_begin "after_review: a file the conductor can't read counts as full"
lc 'after_reviewed = "quick"' "$CI_RAN"'vc_after_review_quick me 2>&1; echo "rc=$?"'
case "$STDOUT" in "WARNING: me: checks_after_review can't be read"*"rc=2") ;; *) fail "$STDOUT" ;; esac

# --- script_tests_before_pr (#4773) ---------------------------------------------------------

case_begin "script_tests_before_pr: near is refused without checks_after_review = quick, and another value at its line"
lc 'script_tests_before_pr = "near"' "$CI_RAN"'vc_load; echo "rc=$?"; echo "$VC_ERROR"'
case "$STDOUT" in "rc=1"*'script_tests_before_pr = "near" needs checks_after_review = "quick"'*) ;; *) fail "near with full: $STDOUT" ;; esac
lc 'script_tests_before_pr = "near"
checks_after_review = "quick"' "$CI_RAN"'vc_load; echo "rc=$?"'
assert_eq "rc=0" "$STDOUT" "near with quick"
lc 'script_tests_before_pr = "all"' 'vc_load; echo "rc=$?"; echo "$VC_ERROR"'
case "$STDOUT" in "rc=1"*'verify.toml:1: script_tests_before_pr must be "affected" or "near", got `all`'*) ;; *) fail "a bad value: $STDOUT" ;; esac

# --- the new setting names (#4605) -----------------------------------------------------------

case_begin "checks_after_review: read as after_review is, under its new name (#4605)"
lc 'checks_after_review = "quick"' "$CI_RAN"'vc_load; echo "rc=$? $VC_AFTER_REVIEW"; vc_after_review_quick t && echo quick'
assert_eq "rc=0 quick
quick" "$STDOUT" "quick"
lc 'checks_after_review = "full"' 'vc_load; echo "rc=$? $VC_AFTER_REVIEW"; vc_after_review_quick t && echo quick'
assert_eq "rc=0 full" "$STDOUT" "full"
lc 'checks_after_review = "quick"' 'vc_load; echo "rc=$?"; echo "$VC_ERROR"'
case "$STDOUT" in "rc=1"*"checks_after_review"*"ran: "*) ;; *) fail "no workflow: $STDOUT" ;; esac

case_begin "checks_after_review and after_review together: refused, naming both (#4605)"
lc 'after_review = "quick"
checks_after_review = "quick"' "$CI_RAN"'vc_load; echo "rc=$?"; echo "$VC_ERROR"'
case "$STDOUT" in "rc=1"*"verify.toml:2: \`after_review\` and \`checks_after_review\` are the same setting"*) ;; *) fail "$STDOUT" ;; esac

case_begin "[review] files_are_code and pick_reviewers_from: the shell sees the old values (#4605)"
lc '[review]
files_are_code = "unless-listed"
pick_reviewers_from = "full-diff"
not_code_globs = ["docs/**"]' 'vc_load; echo "rc=$? $VC_REVIEW_CODE_MODE $VC_REVIEW_DETECT_DIFF"'
assert_eq "rc=0 all-except full" "$STDOUT" "new names"
lc '[review]
code = "all-except"
detect_diff = "full"
not_code_globs = ["docs/**"]' 'vc_load; echo "rc=$? $VC_REVIEW_CODE_MODE $VC_REVIEW_DETECT_DIFF"'
assert_eq "rc=0 all-except full" "$STDOUT" "old names"
lc '[review]
files_are_code = "if-listed"
pick_reviewers_from = "review-scope"' 'vc_load; echo "rc=$? $VC_REVIEW_CODE_MODE $VC_REVIEW_DETECT_DIFF"'
assert_eq "rc=0 listed scope" "$STDOUT" "the defaults' new names"

# --- the stage runner's keys (#4114): the shell variables stay as they were ----------------

case_begin "vc_load: the stage runner's keys leave the shell variables unchanged"
lc '[commands]
build = "make"
test = ["make test", { run = "make slow", reader = "exit-code", timeout = 60 }]
lint = ["make lint"]
device = ["make ui"]

[stages]
order = ["lint", "build", "test", "device"]

[[test_when]]
paths = ["ios/**"]
run = "make ui-smoke"
stage = "device"' 'vc_load; echo "rc=$? mode=$VC_COMMAND_MODE build=[$VC_CMD_BUILD] lint=[$VC_CMD_LINT]"'
assert_eq "rc=0 mode=1 build=[make] lint=[make lint]" "$STDOUT" "new keys"

case_begin "vc_load: an unknown stage is a config error naming the line"
lc '[stages]
order = ["lint", "build", "tests", "device"]' 'vc_load; echo "rc=$?"; echo "$VC_ERROR"'
assert_eq 'rc=1
.conductor/verify.toml:2: unknown stage `tests` in [stages] order; the stages are lint, build, test and device' "$STDOUT" "unknown stage"

finish
