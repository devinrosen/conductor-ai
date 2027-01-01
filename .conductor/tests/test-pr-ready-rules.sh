#!/usr/bin/env bash
# The merge check's rules, pr-ready-rules.py, and what a repo may put in their place (#4126). The
# rules' own tests are in pr_ready_rules_test.py, which the first case runs in one process. The
# others run check-pr-ready.sh as the pinned base's script in a repo with rules of its own, end to end
# against the stub gh of lib-verify-and-merge.sh. The floor under the rules has its unit tests in
# conductor-core's pipeline::pr_ready.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.53.0 or later"
command -v python3 >/dev/null 2>&1 || die "python3 is not installed"

source "$(dirname "$0")/lib-verify-and-merge.sh" || exit 1

case_begin "the rules: every rule passes, fails and meets missing data (pr_ready_rules_test.py)"
out=$(python3 -B "$(dirname "$0")/pr_ready_rules_test.py" 2>&1) || fail "$out"

# own_rules NAME TEXT — new_case in a repo that pins this checkout's .conductor as its base and has
# the rules TEXT in .conductor/scripts/NAME. They aren't committed: only the lookup matters here.
own_rules() {
  new_case
  own=$(scratch_dir)
  mkdir -p "$own/scripts"
  printf '%s\n' "$2" > "$own/scripts/$1"
  chmod +x "$own/scripts/$1"
}
run_own() { run_ready CONDUCTOR_PIPELINE_BASE="$(dirname "$SCRIPTS")" CONDUCTOR_PIPELINE_REPO="$own" "$@"; }

case_begin "a repo's own rules, in bash, replace the base's (#4126)"
own_rules pr-ready-rules.sh '#!/usr/bin/env bash
jq -c "{decision: \"refuse\", reasons: [{rule: \"freeze\", text: \"no merges into \(.pr.base) today\"}]}"'
run_own
assert_exit 1
assert_last_stderr "FLOW_STOP: not merged: no merges into release/0.22.2 today"

case_begin "a repo's rules call the base's and add a reason (#4126)"
own_rules pr-ready-rules.py '#!/usr/bin/env python3
import json, os, subprocess, sys
text = sys.stdin.read()
base = os.path.join(os.environ["CONDUCTOR_PIPELINE_BASE"], "scripts", "pr-ready-rules.py")
answer = subprocess.run([sys.executable, "-I", "-B", base], input=text, text=True, check=True,
                        stdout=subprocess.PIPE).stdout
decision = json.loads(answer)
if not json.loads(text)["pr"]["title"].startswith("feat"):
    refused = decision["decision"] == "refuse"
    decision["reasons"] = (decision["reasons"] if refused else []) + [
        {"rule": "title", "text": "the title is no feature"}]
    decision["decision"] = "refuse"
print(json.dumps(decision))'
run_own
assert_exit 1
assert_last_stderr "FLOW_STOP: not merged: the title is no feature"
set_pr '.isDraft = true'
run_own
assert_exit 1
assert_stderr_contains "Note: the title is no feature"
assert_last_stderr "FLOW_STOP: not merged: PR #7 is a draft"
set_pr '.isDraft = false | .title = "feat: a thing"'
run_own
assert_exit 0
assert_marker pr_ready

# broken NAME TEXT WANT — these rules refuse, and the message has WANT.
broken() {
  own_rules "$1" "$2"
  run_own
  assert_exit 1
  assert_stop_marker
  assert_stderr_contains "$3"
  assert_eq "" "$STDOUT" "stdout"
}

case_begin "rules that crash or print nothing refuse, and are named with their layer (#4126)"
broken pr-ready-rules.py 'raise SystemExit(3)' "pr-ready-rules.py (repo) exited 3"
broken pr-ready-rules.sh 'cat > /dev/null' "pr-ready-rules.sh (repo) printed nothing"

case_begin "an answer that is no decision refuses and names the field (#4126)"
broken pr-ready-rules.sh 'echo "{\"decision\": \"merge\", \"reasons\": [{\"rule\": \"r\", \"text\": \"t\"}]}"' \
  'pr-ready-rules.sh (repo) printed no valid decision: `decision` must be one of'
broken pr-ready-rules.sh 'echo "{\"decision\": \"ready\", \"reasons\": []}"' \
  'pr-ready-rules.sh (repo) printed no valid decision: `reasons`'

ALWAYS_READY='echo "{\"decision\": \"ready\", \"reasons\": [{\"rule\": \"r\", \"text\": \"always\"}]}"'

case_begin "rules that always answer ready don't get a failing check past the floor (#4126)"
own_rules pr-ready-rules.sh "$ALWAYS_READY"
run_own
assert_exit 0
assert_marker pr_ready
echo '[{"name":"Test","bucket":"fail"}]' > "$stub/checks.json"
run_own
assert_exit 1
assert_stop_marker
assert_stderr_contains "required check failing: Test"
assert_eq "" "$STDOUT" "stdout"

case_begin "an answer about the checks that is empty or cut off never gives ready (#4126)"
for answer in '' '[{"name":"Test","buck'; do
  own_rules pr-ready-rules.sh "$ALWAYS_READY"
  printf '%s' "$answer" > "$stub/checks.json"
  run_own
  assert_exit 1
  assert_eq "" "$STDOUT" "stdout with the repo's rules"
  run_ready
  assert_exit 1
  assert_stderr_contains "could not read required checks"
  assert_eq "" "$STDOUT" "stdout with the base's rules"
done

finish
