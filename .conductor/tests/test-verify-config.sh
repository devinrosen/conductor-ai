#!/usr/bin/env bash
# lib-verify-config.sh: the .conductor/verify.toml parser, the defaults and the crate
# resolution (#3569). Scratch repos and a stub cargo only; never the real verify.toml.
set -uo pipefail
source "$(dirname "$0")/lib.sh"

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

case_begin "an empty file is the defaults too"
lc "" 'vc_load && echo "cmd=${VC_CONDUCTOR[*]}"'
assert_eq "cmd=conductor" "$STDOUT" "defaults"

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

# --- multi-line arrays (#3670) ----------------------------------------------------------

case_begin "a multi-line array: one element per line, no trailing comma"
lc 'crates = [
  "beta",
  "alpha"
]' 'vc_load || { echo "ERR $VC_ERROR"; exit 1; }; vc_resolve_crates; printf "%s\n" "$VC_CRATES" | tr "\t" ":"'
assert_eq "beta:crates/beta
alpha:crates/alpha" "$STDOUT" "crates"

case_begin "a multi-line array: a trailing comma, comments and blank lines between elements"
lc '[features]
alpha = [   # comment after the bracket
  # a comment line
  "f1",   # comment after an element

  "f2", "f3",
]
beta = ["g"]' 'vc_load || { echo "ERR $VC_ERROR"; exit 1; }; echo "alpha=$(vc_features alpha) beta=$(vc_features beta)"'
assert_eq "alpha=--features f1,f2,f3 beta=--features g" "$STDOUT" "features"

case_begin "a multi-line array: the [commands] lint shape from conductor-mobile-ios#289"
lc '[commands]
lint = [
  "swift package plugin --allow-writing-to-package-directory swiftformat . --lint",
  "swift package plugin --allow-writing-to-package-directory swiftlint lint || true",
]
fix = ["swiftformat ."]' 'vc_load || { echo "ERR $VC_ERROR"; exit 1; }; printf "%s\n" "$VC_CMD_LINT"; echo "fix=$VC_CMD_FIX"'
assert_eq "swift package plugin --allow-writing-to-package-directory swiftformat . --lint
swift package plugin --allow-writing-to-package-directory swiftlint lint || true
fix=swiftformat ." "$STDOUT" "lint commands"

case_begin "a multi-line array: elements on the opening line and a comma on the next line"
lc 'crates = ["alpha",
  "beta"
  , "root"]' 'vc_load || { echo "ERR $VC_ERROR"; exit 1; }; printf "%s\n" "$_VC_CFG_CRATES" | paste -sd, -'
assert_eq "alpha,beta,root" "$STDOUT" "crates"

case_begin "a multi-line empty array sets the key; keys and tables after it are still read"
lc '[review]
code_names = [
]
code_extensions = [
  "swift",
]
detect_diff = "full"

[smoke_inputs]
x = ["k=v"]' 'vc_load || { echo "ERR $VC_ERROR"; exit 1; }; echo "names=$VC_REVIEW_CODE_NAMES_SET[$VC_REVIEW_CODE_NAMES] ext=$VC_REVIEW_CODE_EXTENSIONS diff=$VC_REVIEW_DETECT_DIFF x=$(vc_smoke_inputs x)"'
assert_eq "names=1[] ext=swift diff=full x=k=v" "$STDOUT" "review"

case_begin "a multi-line array with CRLF line endings"
lc "$(printf 'crates = [\r\n  "alpha",\r\n  "beta",\r\n]\r\ntemplates = "tpl"\r')" 'vc_load || { echo "ERR $VC_ERROR"; exit 1; }; echo "$(printf "%s\n" "$_VC_CFG_CRATES" | paste -sd, -) tpl=$VC_TEMPLATES"'
assert_eq "alpha,beta tpl=tpl" "$STDOUT" "crlf"

# --- rejections: each must name the file and line, never be misread ---------------------

reject() { # NAME CONFIG EXPECTED_SUBSTRING
  case_begin "rejects $1"
  lc "$2" 'vc_load; echo "rc=$?"; echo "$VC_ERROR"'
  case "$STDOUT" in
    "rc=1
"*"$3"*) ;;
    *) fail "expected rc=1 and [$3]; got: $STDOUT" ;;
  esac
}
reject "an unknown key" 'crates = ["a"]
verbose = "yes"' ".conductor/verify.toml:2: unknown key"
reject "an unknown table" '[verify]
x = "y"' ".conductor/verify.toml:1: unknown table [verify]"
reject "an unknown key in a table" '[prebuild]
cmd = "x"' ".conductor/verify.toml:2: unknown key"
reject "an unclosed multi-line array" 'templates = "tpl"
crates = [
  "a",
  "b",' ".conductor/verify.toml:2: unterminated array: missing ]"
reject "an unclosed array followed by a table" 'crates = [
  "a",
[prebuild]
command = "x"' ".conductor/verify.toml:3: nested arrays are not supported"
reject "a missing comma between lines" 'crates = [
  "a"
  "b"
]' ".conductor/verify.toml:3: expected , or ] in the array"
reject "a nested array on a continuation line" 'crates = [
  ["a"],
]' ".conductor/verify.toml:2: nested arrays are not supported"
reject "an inline table on a continuation line" 'crates = [
  { a = "b" },
]' ".conductor/verify.toml:2: inline tables are not supported"
reject "an unquoted element on a continuation line" 'crates = [
  a,
]' ".conductor/verify.toml:2: array elements must be quoted strings"
reject "a double comma across lines" 'crates = [
  "a",
  ,
]' ".conductor/verify.toml:3: expected a quoted string before \`,\`"
reject "a leading comma" 'crates = [, "a"]' "expected a quoted string before \`,\`"
reject "a double comma" 'crates = ["a",, "b"]' "expected a quoted string before \`,\`"
reject "text after a multi-line array" 'crates = [
  "a",
] extra' ".conductor/verify.toml:3: unexpected text after the array"
reject "a multi-line array for a string key" 'templates = [
  "a",
]' ".conductor/verify.toml:1: \`templates\` must be a string"
reject "an unterminated string in a multi-line array" 'crates = [
  "a,
]' ".conductor/verify.toml:2: unterminated or unsupported string"
reject "a bad smoke input inside a multi-line array" '[smoke_inputs]
x = [
  "k=v",
  "novalue",
]' ".conductor/verify.toml:4: smoke_inputs entries must be k=v"
reject "an unquoted value" 'templates = tpl' ".conductor/verify.toml:1: the value of \`templates\` must be a quoted string"
reject "an inline table" 'crates = { a = 1 }' "must be a quoted string or an array"
reject "an array where a string belongs" 'templates = ["a"]' "\`templates\` must be a string"
reject "a string where an array belongs" 'crates = "a"' "\`crates\` must be an array"
reject "an unquoted array element" 'crates = [a, b]' "array elements must be quoted strings"
reject "text after a value" 'templates = "a" extra' "unexpected text after the string"
reject "text after an array" 'crates = ["a"] extra' "unexpected text after the array"
reject "an unterminated string" 'templates = "abc' "unterminated or unsupported string"
reject "an unsupported escape" 'templates = "a\nb"' "unterminated or unsupported string"
reject "a duplicate key" 'templates = "a"
templates = "b"' ".conductor/verify.toml:2: duplicate key"
reject "a duplicate table" '[features]
[features]' "duplicate table"
reject "a dotted key" 'prebuild.command = "x"' "dotted keys are not supported"
reject "an array of tables" '[[prebuild]]' "malformed table header"
reject "a missing =" 'crates ["a"]' "expected \`=\`"
reject "a smoke input without =" '[smoke_inputs]
x = ["novalue"]' "smoke_inputs entries must be k=v"
reject "a feature with a space" '[features]
a = ["x y"]' "feature names may use"
reject "an empty conductor command" 'conductor = ""' "conductor must not be empty"
reject "an element -- in clippy_args" 'clippy_args = ["--all-features", "--"]' "lint flags after"
reject "a string clippy_args" 'clippy_args = "--all-features"' "\`clippy_args\` must be an array"
reject "a duplicate clippy_args" 'clippy_args = ["-q"]
clippy_args = ["-q"]' ".conductor/verify.toml:2: duplicate key"
reject "a prebuild without creates" '[prebuild]
command = "make"' "[prebuild] needs both command and creates"

case_begin "a quoted key and CRLF line endings parse"
lc "$(printf '[features]\r\n"a-b" = ["x"]\r\n')" 'vc_load && vc_features a-b'
assert_eq "--features x" "$STDOUT" "features"

case_begin "clippy_args: unset and empty give no args, elements stay separate"
lc NONE 'vc_load; echo "n=${#VC_CLIPPY_ARGS[@]}"'
assert_eq "n=0" "$STDOUT" "no file"
lc 'clippy_args = []' 'vc_load; echo "n=${#VC_CLIPPY_ARGS[@]}"'
assert_eq "n=0" "$STDOUT" "empty array"
lc 'clippy_args = ["--features", "a b", "--all-features"]' 'vc_load; echo "n=${#VC_CLIPPY_ARGS[@]}"; printf "[%s]\n" "${VC_CLIPPY_ARGS[@]}"'
assert_eq "n=3
[--features]
[a b]
[--all-features]" "$STDOUT" "three elements"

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

case_begin "path_crates: parses into path<TAB>crate lines, trailing slash stripped"
lc "$PC" 'vc_load; echo "rc=$?"; printf "%s\n" "$VC_PATH_CRATES" | tr "\t" ":"'
assert_eq "rc=0
.conductor:alpha
.conductor:beta
docs:beta
Makefile:alpha" "$STDOUT" "VC_PATH_CRATES"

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

case_begin "path_crates: an empty array maps nothing"
lc '[path_crates]
"docs/" = []' 'vc_load; echo "rc=$? [$VC_PATH_CRATES] [$(vc_path_crates_of docs/x)]"'
assert_eq "rc=0 [] []" "$STDOUT" "empty"

case_begin "path_crates: a crate that is not a workspace member is an error naming the file and crate"
lc '[path_crates]
"docs/" = ["nope"]' 'vc_load; vc_resolve_crates; echo "rc=$?"; echo "$VC_ERROR"'
case "$STDOUT" in
  "rc=1
.conductor/verify.toml: [path_crates] \"docs\" lists \`nope\`, which is not a checked crate"*"alpha beta root"*) ;;
  *) fail "got: $STDOUT" ;;
esac

case_begin "path_crates: a member that crates leaves out is an error"
lc 'crates = ["alpha"]

[path_crates]
"docs/" = ["beta"]' 'vc_load; vc_resolve_crates; echo "rc=$?"; echo "$VC_ERROR"'
case "$STDOUT" in
  "rc=1
.conductor/verify.toml: [path_crates] \"docs\" lists \`beta\`, which is not a checked crate (checked: alpha)"*) ;;
  *) fail "got: $STDOUT" ;;
esac

case_begin "path_crates: membership is checked when cargo metadata fails with a crates list too"
lc 'crates = ["alpha"]

[path_crates]
"docs/" = ["beta"]' 'touch "$CARGO_STUB_DIR/metadata_fail"; vc_load; vc_resolve_crates; echo "rc=$?"'
assert_eq "rc=1" "$STDOUT" "metadata failure"

case_begin "path_crates: vc_load alone does not check membership"
lc '[path_crates]
"docs/" = ["nope"]' 'vc_load; echo "rc=$?"'
assert_eq "rc=0" "$STDOUT" "vc_load"

reject "an empty path_crates key" '[path_crates]
"" = ["alpha"]' "not empty or absolute"
reject "an absolute path_crates key" '[path_crates]
"/etc" = ["alpha"]' "not empty or absolute"
reject "a string path_crates value" '[path_crates]
".conductor/" = "alpha"' "\`.conductor/\` must be an array"
reject "an unquoted dotted path_crates key" '[path_crates]
.conductor = ["a"]' "expected a key"
reject "a bad crate name in path_crates" '[path_crates]
"x/" = ["a b"]' "crate names"
reject "a duplicate path_crates table" '[path_crates]
"a/" = ["alpha"]
[path_crates]' "duplicate table"

# --- [review] (#3628) ---------------------------------------------------------------------

case_begin "review: the three keys parse"
lc '[review]
code_extensions = ["swift", "py", "tar.gz"]
code_names = ["Package.resolved", "Makefile"]
detect_diff = "full"' 'vc_load; echo "rc=$?"
echo "ext=$(printf "%s" "$VC_REVIEW_CODE_EXTENSIONS" | paste -sd, -) set=$VC_REVIEW_CODE_EXTENSIONS_SET"
echo "names=$(printf "%s" "$VC_REVIEW_CODE_NAMES" | paste -sd, -) set=$VC_REVIEW_CODE_NAMES_SET"
echo "diff=$VC_REVIEW_DETECT_DIFF"'
assert_eq "rc=0
ext=swift,py,tar.gz set=1
names=Package.resolved,Makefile set=1
diff=full" "$STDOUT" "review"

case_begin "review: no table leaves the defaults"
lc NONE 'vc_load; echo "[$VC_REVIEW_CODE_EXTENSIONS] $VC_REVIEW_CODE_EXTENSIONS_SET [$VC_REVIEW_CODE_NAMES] $VC_REVIEW_CODE_NAMES_SET $VC_REVIEW_DETECT_DIFF"'
assert_eq "[] 0 [] 0 scope" "$STDOUT" "no file"
lc 'templates = "tpl"' 'vc_load; echo "[$VC_REVIEW_CODE_EXTENSIONS] $VC_REVIEW_CODE_EXTENSIONS_SET [$VC_REVIEW_CODE_NAMES] $VC_REVIEW_CODE_NAMES_SET $VC_REVIEW_DETECT_DIFF"'
assert_eq "[] 0 [] 0 scope" "$STDOUT" "no table"

case_begin "review: an empty array sets the flag with no entries"
lc '[review]
code_extensions = []
code_names = []' 'vc_load; echo "rc=$? [$VC_REVIEW_CODE_EXTENSIONS] $VC_REVIEW_CODE_EXTENSIONS_SET [$VC_REVIEW_CODE_NAMES] $VC_REVIEW_CODE_NAMES_SET"'
assert_eq "rc=0 [] 1 [] 1" "$STDOUT" "empty"

case_begin "review: detect_diff = scope is accepted"
lc '[review]
detect_diff = "scope"' 'vc_load; echo "rc=$? $VC_REVIEW_DETECT_DIFF"'
assert_eq "rc=0 scope" "$STDOUT" "scope"

reject "an unknown key in [review]" '[review]
code_ext = ["swift"]' ".conductor/verify.toml:2: unknown key \`code_ext\` in [review]"
reject "a code extension with a leading dot" '[review]
code_extensions = [".swift"]' "code_extensions entries are extensions without the dot"
reject "a glob code extension" '[review]
code_extensions = ["*.swift"]' "code_extensions entries are extensions without the dot"
reject "an empty code extension" '[review]
code_extensions = [""]' "code_extensions entries are extensions without the dot"
reject "a code name with a directory" '[review]
code_names = ["a/b"]' "code_names entries are file names"
reject "a glob code name" '[review]
code_names = ["Package.*"]' "code_names entries are file names"
reject "an empty code name" '[review]
code_names = [""]' "code_names entries are file names"
reject "an unknown detect_diff" '[review]
detect_diff = "partial"' "detect_diff must be"
reject "a string code_extensions" '[review]
code_extensions = "swift"' "\`code_extensions\` must be an array"
reject "an array detect_diff" '[review]
detect_diff = ["full"]' "\`detect_diff\` must be a string"
reject "a duplicate [review] table" '[review]
[review]' "duplicate table"

# --- [review] deny-list mode (#3664) ---------------------------------------------------------

case_begin "review: the deny-list keys parse"
lc '[review]
code = "all-except"
include_conductor = true
not_code_extensions = ["md", "png"]
not_code_globs = [
  "docs/**",   # prose
  "*.xcassets/**",
]' 'vc_load; echo "rc=$? mode=$VC_REVIEW_CODE_MODE inc=$VC_REVIEW_INCLUDE_CONDUCTOR"
echo "ext=$(printf "%s" "$VC_REVIEW_NOT_CODE_EXTENSIONS" | paste -sd, -)"
echo "globs=$(printf "%s" "$VC_REVIEW_NOT_CODE_GLOBS" | paste -sd, -)"'
assert_eq "rc=0 mode=all-except inc=1
ext=md,png
globs=docs/**,*.xcassets/**" "$STDOUT" "deny-list"

case_begin "review: the deny-list defaults"
lc NONE 'vc_load; echo "$VC_REVIEW_CODE_MODE [$VC_REVIEW_NOT_CODE_EXTENSIONS] [$VC_REVIEW_NOT_CODE_GLOBS] $VC_REVIEW_INCLUDE_CONDUCTOR"'
assert_eq "listed [] [] 0" "$STDOUT" "no file"
lc '[review]
detect_diff = "full"' 'vc_load; echo "$VC_REVIEW_CODE_MODE [$VC_REVIEW_NOT_CODE_EXTENSIONS] [$VC_REVIEW_NOT_CODE_GLOBS] $VC_REVIEW_INCLUDE_CONDUCTOR"'
assert_eq "listed [] [] 0" "$STDOUT" "no deny-list keys"

case_begin "review: code = listed with include_conductor and code_extensions"
lc '[review]
code = "listed"
include_conductor = true
code_extensions = ["py"]' 'vc_load; echo "rc=$? $VC_REVIEW_CODE_MODE $VC_REVIEW_INCLUDE_CONDUCTOR $VC_REVIEW_CODE_EXTENSIONS"'
assert_eq "rc=0 listed 1 py" "$STDOUT" "listed"

case_begin "review: include_conductor = false, and a comment after a bool"
lc '[review]
include_conductor = false # off' 'vc_load; echo "rc=$? $VC_REVIEW_INCLUDE_CONDUCTOR"'
assert_eq "rc=0 0" "$STDOUT" "false"
lc '[review]
include_conductor = true   # on' 'vc_load; echo "rc=$? $VC_REVIEW_INCLUDE_CONDUCTOR"'
assert_eq "rc=0 1" "$STDOUT" "true with a comment"

case_begin "review: an empty not_code list is accepted in all-except mode"
lc '[review]
code = "all-except"
not_code_globs = []' 'vc_load; echo "rc=$? $VC_REVIEW_CODE_MODE [$VC_REVIEW_NOT_CODE_GLOBS]"'
assert_eq "rc=0 all-except []" "$STDOUT" "empty"

reject "an unknown code mode" '[review]
code = "deny"' "code must be \"listed\" or \"all-except\""
reject "a quoted include_conductor" '[review]
include_conductor = "true"' "\`include_conductor\` must be true or false"
reject "an include_conductor of yes" '[review]
include_conductor = yes' "\`include_conductor\` must be true or false"
reject "text after a bool" '[review]
include_conductor = true false' "\`include_conductor\` must be true or false"
reject "an array include_conductor" '[review]
include_conductor = [true]' "\`include_conductor\` must be true or false"
reject "a bool for a string key" '[review]
detect_diff = true' "the value of \`detect_diff\` must be a quoted string"
reject "a not_code extension with a leading dot" '[review]
code = "all-except"
not_code_extensions = [".md"]' "not_code_extensions entries are extensions without the dot"
reject "an empty not_code glob" '[review]
code = "all-except"
not_code_globs = [""]' "not_code_globs entries are patterns on the repo-relative path"
reject "an absolute not_code glob" '[review]
code = "all-except"
not_code_globs = ["/docs/**"]' "not_code_globs entries are patterns on the repo-relative path"
reject "not_code_globs without code = all-except" '[review]
not_code_globs = ["docs/**"]' ".conductor/verify.toml: [review] \`not_code_globs\` needs code = \"all-except\""
reject "an empty not_code_extensions in listed mode" '[review]
code = "listed"
not_code_extensions = []' "[review] \`not_code_extensions\` needs code = \"all-except\""
reject "code_extensions with code = all-except" '[review]
code = "all-except"
code_extensions = ["swift"]' "[review] \`code_extensions\` is the allow-list; it can't be combined with code = \"all-except\""
reject "code_names with code = all-except" '[review]
code_names = []
code = "all-except"' "[review] \`code_names\` is the allow-list"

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

case_begin "commands: without the table it is cargo mode"
lc 'crates = ["alpha"]' 'vc_load; vc_command_mode || echo "rc=$? mode=$VC_COMMAND_MODE"'
assert_eq "rc=1 mode=0" "$STDOUT" "cargo mode"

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

reject "an unknown key in [commands]" '[commands]
check = ["x"]' ".conductor/verify.toml:2: unknown key \`check\` in [commands]"
reject "build given as an array" '[commands]
build = ["make"]' "\`build\` must be a string"
reject "test given as a string" '[commands]
test = "make test"' "\`test\` must be an array"
reject "an empty command" '[commands]
lint = ["swiftlint", "  "]' "[commands] \`lint\` must not hold an empty command"
reject "an empty build" '[commands]
build = ""' "[commands] \`build\` must not hold an empty command"
reject "crates with [commands]" 'crates = ["alpha"]
[commands]' "[commands] replaces cargo; remove \`crates\`"
reject "an empty crates with [commands]" 'crates = []
[commands]' "remove \`crates\`"
reject "clippy_args with [commands]" 'clippy_args = ["-q"]
[commands]' "remove \`clippy_args\`"
reject "[features] with [commands]" '[commands]
[features]
alpha = ["x"]' "remove \`[features]\`"
reject "[path_crates] with [commands]" '[path_crates]
"docs/" = ["alpha"]
[commands]' "remove \`[path_crates]\`"
reject "[prebuild] with [commands]" '[commands]
[prebuild]
command = "make"
creates = "out"' "remove \`[prebuild]\`"
reject "a duplicate [commands] table" '[commands]
[commands]' "duplicate table"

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

finish
