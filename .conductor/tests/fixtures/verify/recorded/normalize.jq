# normalize.jq — a verify result with the wanted differences between the shell verify.sh and
# `conductor pipeline verify` removed (#4114), for the recorded cases (cases.sh): `stage`,
# `stages` and `load_at_start` dropped, `seconds` and the ` (N s)` context times dropped, the
# tested commit's hash replaced, the checks, the context's FAIL blocks and its PASS names
# sorted, and the build stage's precheck checks left out (the shell verify's `cargo build` too:
# the test-target build is the compile check now, #4205).
def strip_times: gsub(" \\([0-9]+ s\\)"; "");
def precheck: . == "test targets compile" or . == "pending snapshots" or . == "cargo build";
def sort_names: split(", ") | map(select(precheck | not)) | sort | join(", ");
def norm_context:
  strip_times
  | if startswith("FAIL:") then
      (if test("\nPASS: [^\n]*\\.$") then capture("^(?<f>[\\s\\S]*)\nPASS: (?<p>[^\n]*)\\.$")
       else {f: ., p: null} end) as $m
      | ($m.f | ltrimstr("FAIL:") | split("\n[")) as $parts
      | "FAIL:" + $parts[0] + ($parts[1:] | map("\n[" + .) | sort | join(""))
        + (if $m.p == null then "" else "\nPASS: " + ($m.p | sort_names) + "." end)
    elif test("^PASS: [^\n]*\\.$") and (test("checks skipped") | not) then
      "PASS: " + (ltrimstr("PASS: ") | rtrimstr(".") | sort_names) + "."
    else . end;
del(.stage, .stages, .load_at_start)
| .tested_sha |= (if . == "" then "" else "SHA" end)
| .checks |= (map(select(.name | precheck | not) | .seconds = 0) | sort_by(.name))
| .context |= norm_context
