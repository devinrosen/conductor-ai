//! The runner's parts on their own: the command runner, the flaky rerun's test finder, the
//! result and its context, the per-stage store and `--summary`'s merge, the schema check and
//! the tripwire's text, and skipping a stage whose files haven't changed (#4116), end to end
//! against scratch repos. The rest of the whole runner against scratch repos is in the shell
//! suites (`test-verify-stages.sh`, `test-verify-recorded.sh`, `test-verify-override.sh`).

use std::io::Write;
use std::time::{Duration, Instant};

use runkon_flow::dsl::ScriptExtensions;
use serde_json::{json, Value};

use super::echo::{ECHO_FLUSH_GRACE, ECHO_PREFIX, ECHO_WRITE_MAX, HEADER_PREFIX};
use super::exec::{self, Ended, Spec};
use super::host::OnBase;
use super::progress::{SharedSink, WARNINGS_AGAIN};
use super::result::{compact_json, flow_output_json, Common, Recorder, StageStatus};
use super::schema::{self, Misfit, ScriptSource};
use super::store::{self, Got, Store};
use super::*;
use crate::pipeline::verify_config::OutputSettings;

/// A host without a `pipeline.toml`: the default script endings, no problem with
/// `checks_after_review`, and the device stage never left to the base branch. The real one is
/// tested in conductor-core.
pub(super) const HOST: VerifyHost = VerifyHost {
    script_extensions: |_| Ok(ScriptExtensions::default()),
    after_review_problem: |_, _| None,
    device_on_base: |_, _, _| OnBase {
        on_base: false,
        reason: "the test host never leaves it there".to_string(),
        passed_on: None,
        note: String::new(),
    },
};

fn s(items: &[&str]) -> Vec<String> {
    items.iter().map(|x| x.to_string()).collect()
}

// --- the command labels ---------------------------------------------------------------------

#[test]
fn cmd_labels_are_cut_at_60_characters_and_numbered_when_repeated() {
    assert_eq!(cmd_label("test", "make test"), "test: make test");
    let long = "x".repeat(61);
    assert_eq!(
        cmd_label("lint", &long),
        format!("lint: {}…", "x".repeat(59))
    );
    let got = cmd_checks("test", &s(&["make test", "", "make test", "make test"]));
    let labels: Vec<&str> = got.iter().map(|(l, _, _)| l.as_str()).collect();
    assert_eq!(
        labels,
        [
            "test: make test",
            "test: make test (2)",
            "test: make test (3)"
        ]
    );
    // The index is the command's place in the list, for its `reader` and `timeout`.
    let idx: Vec<usize> = got.iter().map(|(_, _, i)| *i).collect();
    assert_eq!(idx, [0, 2, 3]);
}

#[test]
fn precheck_files_and_pending_snapshots() {
    for p in [
        "a/b.rs",
        "Cargo.toml",
        "x/Cargo.lock",
        "build.rs",
        "s/t.snap",
    ] {
        assert!(is_precheck_file(p), "{p}");
    }
    for p in ["README.md", "a/Cargo.toml.bak", "x.snap.new"] {
        assert!(!is_precheck_file(p), "{p}");
    }
    let d = tempfile::tempdir().unwrap();
    for f in [
        "a/x.snap.new",
        "target/y.snap.new",
        "b/target/z.snap.new",
        "c.snap",
    ] {
        let p = d.path().join(f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "").unwrap();
    }
    let found: Vec<String> = snap_new_files(d.path())
        .iter()
        .map(|p| p.strip_prefix(d.path()).unwrap().display().to_string())
        .collect();
    // Only the top-level target/ is skipped, as `find . -path ./target -prune`.
    assert_eq!(found, s(&["a/x.snap.new", "b/target/z.snap.new"]));
}

#[test]
fn a_snapshots_prefix_names_a_program_or_a_module_of_one() {
    let d = tempfile::tempdir().unwrap();
    for f in [
        "tests/single.rs",
        "tests/folder/main.rs",
        "tests/all/main.rs",
        "tests/all/moved.rs",
        // A program of its own wins over a module with its name.
        "tests/all/single.rs",
        "tests/all/folder.rs",
        // No program: a folder without a main.rs.
        "tests/common/helper.rs",
    ] {
        let p = d.path().join(f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "").unwrap();
    }
    let program = |name: &str| SnapshotTests::Program(name.to_string());
    for (prefix, want) in [
        ("single", program("single")),
        ("folder", program("folder")),
        (
            "moved",
            SnapshotTests::Module {
                program: "all".to_string(),
                module: "moved".to_string(),
            },
        ),
        ("helper", program("helper")),
        ("nowhere", program("nowhere")),
    ] {
        assert_eq!(snapshot_tests(d.path(), prefix), want, "{prefix}");
    }
}

#[test]
fn the_snapshot_run_calls_programs_and_modules_apart() {
    let program = |name: &str| SnapshotTests::Program(name.to_string());
    let module = SnapshotTests::Module {
        program: "all".to_string(),
        module: "moved".to_string(),
    };
    let programs = s(&["--test", "a", "--test", "b"]);
    let modules = s(&["--test", "all", "--", "moved::"]);
    assert_eq!(
        snapshot_test_args(&[program("a"), program("b"), module.clone()]),
        [programs.clone(), modules.clone()]
    );
    assert_eq!(
        snapshot_test_args(&[program("a"), program("b")]),
        [programs]
    );
    assert_eq!(snapshot_test_args(&[module]), [modules]);
}

#[test]
fn smokes_keep_their_key_order() {
    let out =
        "{\"smokes\": [{\"workflow\": \"b\", \"status\": \"pass\"}, {\"workflow\": \"a\"}]}\n";
    let got = smokes_of(out).expect("smokes");
    let texts: Vec<&str> = got.iter().map(|r| r.get()).collect();
    assert_eq!(
        texts,
        [
            "{\"workflow\":\"b\",\"status\":\"pass\"}",
            "{\"workflow\":\"a\"}"
        ]
    );
    assert!(smokes_of("{\"other\": 1}").is_none());
}

#[test]
fn script_invocation_runs_sh_through_bash_and_the_rest_directly() {
    assert_eq!(
        script_invocation(Path::new("/x/verify.sh")),
        ("bash".to_string(), s(&["/x/verify.sh"]))
    );
    assert_eq!(
        script_invocation(Path::new("/x/verify.py")),
        ("/x/verify.py".to_string(), Vec::new())
    );
}

#[test]
fn jq_text_and_timed_out_or() {
    assert_eq!(jq_text(&json!("a")), "a");
    assert_eq!(jq_text(&Value::Null), "null");
    assert_eq!(jq_text(&json!(3)), "3");
    assert_eq!(
        timed_out_or(&Ended::TimedOut { secs: 5 }, "failed"),
        "timed out after 5 s"
    );
    assert_eq!(timed_out_or(&Ended::Exited { code: 1 }, "failed"), "failed");
}

// --- exec -----------------------------------------------------------------------------------

fn bash(cmd: &str, dir: &Path) -> (Ended, String) {
    let log = dir.join("out.log");
    let ended = exec::run(&Spec::bash(cmd, dir, exec::clean_env(), log.clone())).expect("run");
    (
        ended,
        String::from_utf8_lossy(&std::fs::read(log).unwrap()).into_owned(),
    )
}

#[test]
fn a_command_exits_with_its_code_and_its_output_merged_in_order() {
    let d = tempfile::tempdir().unwrap();
    let (ended, out) = bash("echo one; echo two >&2; echo three; exit 3", d.path());
    assert_eq!(ended, Ended::Exited { code: 3 });
    assert_eq!(out, "one\ntwo\nthree\n");
    assert_eq!(ended.describe(), "exited 3");
    assert!(!ended.success());
}

#[test]
fn a_command_killed_by_a_signal_reads_as_128_plus_the_signal() {
    let d = tempfile::tempdir().unwrap();
    let (ended, _) = bash("kill -9 $$", d.path());
    assert_eq!(ended, Ended::Exited { code: 137 });
}

#[test]
fn a_command_that_cant_start_is_not_started_with_the_reason_in_its_log() {
    let d = tempfile::tempdir().unwrap();
    let log = d.path().join("out.log");
    let spec = Spec {
        program: "/nonexistent/verify-tool".to_string(),
        args: Vec::new(),
        cwd: d.path().to_path_buf(),
        env: exec::clean_env(),
        timeout: None,
        capture: exec::Capture::Merged(log.clone()),
    };
    assert_eq!(exec::run(&spec).unwrap(), Ended::NotStarted);
    assert_eq!(Ended::NotStarted.code(), 127);
    let text = std::fs::read_to_string(log).unwrap();
    assert!(
        text.starts_with("could not start `/nonexistent/verify-tool`"),
        "{text}"
    );
}

#[test]
fn a_time_limit_ends_the_whole_process_group() {
    let d = tempfile::tempdir().unwrap();
    let pidfile = d.path().join("pid");
    let cmd = format!("sleep 60 & echo $! > {}; wait", pidfile.display());
    let log = d.path().join("out.log");
    let t0 = Instant::now();
    let ended =
        exec::run(&Spec::bash(&cmd, d.path(), exec::clean_env(), log).with_timeout(Some(1)))
            .unwrap();
    assert_eq!(ended, Ended::TimedOut { secs: 1 });
    assert_eq!(ended.code(), 124);
    assert_eq!(ended.describe(), "timed out after 1 s");
    assert!(t0.elapsed() < Duration::from_secs(20), "{:?}", t0.elapsed());
    let pid: i32 = std::fs::read_to_string(pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // The background sleep was in the group: it is gone (allow a moment for its reaping).
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        // SAFETY: kill with signal 0 only checks that the process exists.
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        if !alive {
            break;
        }
        assert!(Instant::now() < deadline, "sleep {pid} still runs");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_background_process_holding_the_output_doesnt_hang_the_run() {
    let d = tempfile::tempdir().unwrap();
    let pidfile = d.path().join("pid");
    let t0 = Instant::now();
    let (ended, out) = bash(
        &format!("sleep 30 & echo $! > {}; echo started", pidfile.display()),
        d.path(),
    );
    let elapsed = t0.elapsed();
    if let Ok(pid) = std::fs::read_to_string(&pidfile)
        .unwrap_or_default()
        .trim()
        .parse::<i32>()
    {
        // SAFETY: kill(2) on the sleep this test started.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    assert_eq!(ended, Ended::Exited { code: 0 });
    assert!(out.starts_with("started"));
    assert!(elapsed < Duration::from_secs(15), "{elapsed:?}");
}

#[test]
fn endless_output_is_cut_at_the_cap_with_a_marker() {
    let d = tempfile::tempdir().unwrap();
    let cap_plus = exec::SPOOL_CAP + 1024 * 1024;
    let (ended, _) = bash(
        &format!("head -c {cap_plus} /dev/zero | tr '\\0' 'y'"),
        d.path(),
    );
    assert!(ended.success(), "{ended:?}");
    let bytes = std::fs::read(d.path().join("out.log")).unwrap();
    let marker = format!("\n{}\n", exec::TRUNCATED_MARKER);
    assert_eq!(bytes.len() as u64, exec::SPOOL_CAP + marker.len() as u64);
    assert!(bytes.ends_with(marker.as_bytes()));
}

#[test]
fn the_clean_environment_drops_the_engines_variables() {
    const KEPT: [&str; 5] = [
        "CONDUCTOR_HOME",
        "CONDUCTOR_DB_PATH",
        "CONDUCTOR_WORKFLOW_RUN_ID",
        "CONDUCTOR_STEP",
        "CONDUCTOR_POOL_HOLDER",
    ];
    for (k, _) in exec::clean_env() {
        let k = k.to_string_lossy();
        assert!(
            !(k.starts_with("FLOW_") || (k.starts_with("CONDUCTOR_") && !KEPT.contains(&&*k))),
            "{k} kept"
        );
    }
    for k in KEPT.into_iter().chain(["PATH", "HOME"]) {
        assert!(exec::keeps_env(k), "{k} dropped");
    }
    for k in ["CONDUCTOR_BASE_BRANCH", "CONDUCTOR_STEP_ID", "FLOW_STEP"] {
        assert!(!exec::keeps_env(k), "{k} kept");
    }
}

/// `merged-suites.sh` runs the `[[test_when]]` suites itself, with its own copy of the list (#4403).
#[test]
fn merged_suites_keeps_the_same_variables() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../.conductor/scripts/merged-suites.sh");
    let script =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let lists: Vec<&str> = script
        .lines()
        .filter_map(|line| line.strip_prefix("KEPT_ENV=\"")?.strip_suffix('"'))
        .collect();
    let [list] = lists[..] else {
        panic!(
            "merged-suites.sh has {} lines `KEPT_ENV=\"...\"`, not one: point this test at how \
             the script lists the variables it keeps now",
            lists.len()
        );
    };
    let mut in_script: Vec<&str> = list.split_whitespace().collect();
    let mut in_clean_env = exec::KEPT_ENV.to_vec();
    in_script.sort_unstable();
    in_clean_env.sort_unstable();
    assert_eq!(in_script, in_clean_env, "merged-suites.sh and clean_env");
}

// --- flaky ----------------------------------------------------------------------------------

#[test]
fn hunk_ranges_read_the_new_side() {
    let diff = "diff --git a/x b/x\n@@ -1,2 +3,4 @@ fn a\n@@ -10 +20 @@\n@@ -5,3 +7,0 @@\n";
    assert_eq!(flaky::hunk_ranges(diff), vec![(3, 6), (20, 20), (7, 7)]);
}

#[test]
fn tests_in_finds_the_test_fns_a_hunk_touches() {
    let text = "\
mod tests {
    #[test]
    fn first() {
        assert!(true);
    }

    #[tokio::test]
    async fn second() {
        let x = 1;
    }

    #[test]
    fn third() {}
}
";
    // Line 4 is in first; line 9 is in second; line 13 is third (one line).
    assert_eq!(flaky::tests_in(text, &[(4, 4)]), s(&["first"]));
    assert_eq!(flaky::tests_in(text, &[(9, 9)]), s(&["second"]));
    assert_eq!(
        flaky::tests_in(text, &[(1, 14)]),
        s(&["first", "second", "third"])
    );
    assert!(flaky::tests_in(text, &[(6, 6)]).is_empty());
    assert_eq!(flaky::filter_expr(&s(&["a", "b"])), "test(/(^|::)(a|b)$/)");
}

// --- result ---------------------------------------------------------------------------------

fn out() -> OutputSettings {
    OutputSettings::default()
}

#[test]
fn the_context_of_a_pass_a_skip_and_no_checks() {
    let mut r = Recorder::default();
    r.pass("cargo build", "ok", 4);
    r.skip("cargo nextest -p a", "not run: cargo build failed");
    assert_eq!(r.context(None, &out()), "PASS: cargo build (4 s).");
    assert_eq!(
        r.context(Some("nothing to check"), &out()),
        "PASS: nothing to check"
    );
    assert_eq!(
        Recorder::default().context(None, &out()),
        "PASS: no checks ran."
    );
}

#[test]
fn the_context_of_a_failure_is_cut_before_the_pass_line() {
    let mut r = Recorder::default();
    r.pass("cargo fmt", "ok", 1);
    r.fail(
        "cargo clippy -p a",
        "1 error",
        3,
        "error: x",
        &s(&["error: x @ a.rs:1:1"]),
    );
    assert_eq!(
        r.context(None, &out()),
        "FAIL:\n[cargo clippy -p a (3 s)] 1 error\nerror: x\nPASS: cargo fmt (1 s)."
    );
    let short = OutputSettings {
        context_chars: 8,
        ..out()
    };
    assert_eq!(r.context(None, &short), "FAIL:\n[c\nPASS: cargo fmt (1 s).");
}

#[test]
fn the_signature_is_sorted_unique_and_capped() {
    let mut r = Recorder::default();
    r.fail("t", "x", 0, "", &s(&["b", "a", "b", ""]));
    r.fail("plain", "x", 0, "", &[]);
    let common = Common {
        output: OutputSettings {
            max_failures: 2,
            ..out()
        },
        ..Common::default()
    };
    let res = r.result(None, &common, "test", Vec::new());
    assert_eq!(res.failures, s(&["plain", "t: a"]));
    assert_eq!(res.failure_count, 3);
    assert_eq!(res.markers, s(&["has_failures"]));
    assert!(!res.passed);
}

#[test]
fn the_result_keeps_verify_shs_field_order_and_adds_stage_last() {
    let mut r = Recorder::default();
    r.pass("cargo build", "ok", 1);
    let res = r.result(
        None,
        &Common::default(),
        "build",
        vec![StageStatus {
            stage: Stage::Build,
            status: "pass".to_string(),
            seconds: 1,
            note: None,
            passed_on: None,
        }],
    );
    let text = res.flow_output();
    assert!(text.starts_with("<<<FLOW_OUTPUT>>>\n{\"markers\":[],\"context\":"));
    assert!(text.ends_with("\n<<<END_FLOW_OUTPUT>>>\n"));
    let order = [
        "\"markers\"",
        "\"context\"",
        "\"passed\"",
        "\"checks\"",
        "\"smokes\"",
        "\"failures\"",
        "\"failure_count\"",
        "\"leaky\"",
        "\"fix_checks\"",
        "\"tested_sha\"",
        "\"load_at_start\"",
        "\"stage\":",
        "\"stages\"",
    ];
    let at: Vec<usize> = order
        .iter()
        .map(|k| text.find(k).unwrap_or_else(|| panic!("{k}")))
        .collect();
    assert!(at.windows(2).all(|w| w[0] < w[1]), "{text}");
    assert!(!text.contains("\"note\""), "a note only when set: {text}");
}

#[test]
fn compact_json_and_flow_output_json() {
    assert_eq!(
        compact_json("{ \"a\" : [1, 2],\n \"b\": \"x y\\\" z\" }"),
        "{\"a\":[1,2],\"b\":\"x y\\\" z\"}"
    );
    assert_eq!(
        flow_output_json("log\n<<<FLOW_OUTPUT>>>\n{\"a\":1}\n<<<END_FLOW_OUTPUT>>>\n"),
        "{\"a\":1}"
    );
    assert_eq!(flow_output_json("  {\"a\":1}\n"), "{\"a\":1}");
}

// --- store and merge ------------------------------------------------------------------------

fn status(stage: Stage, st: &str, seconds: u64) -> StageStatus {
    StageStatus {
        stage,
        status: st.to_string(),
        seconds,
        note: None,
        passed_on: None,
    }
}

fn common(sha: &str) -> Common {
    Common {
        fix_checks: "- Compile error: `cargo build`".to_string(),
        tested_sha: sha.to_string(),
        load_at_start: "1.50".to_string(),
        output: out(),
    }
}

/// Two stages: build passes, lint fails.
fn build_and_lint() -> (Recorder, Recorder) {
    let mut b = Recorder::default();
    b.pass("cargo build", "ok", 4);
    let mut l = Recorder::default();
    l.pass("cargo fmt", "ok", 1);
    l.fail(
        "cargo clippy -p a",
        "1 error",
        3,
        "error: x\n --> a.rs:1:1",
        &s(&["error: x @ a.rs:1:1"]),
    );
    l.leaky.push("cargo nextest -p a: t".to_string());
    (b, l)
}

#[test]
fn the_summary_of_the_stages_equals_a_run_of_every_stage() {
    let sha = "abc123";
    let c = common(sha);
    let (b, l) = build_and_lint();
    let order = DEFAULT_ORDER.to_vec();
    let statuses = vec![
        status(Stage::Build, "pass", 4),
        status(Stage::Lint, "fail", 4),
        status(Stage::Test, "not_run", 0),
        status(Stage::Device, "not_run", 0),
    ];
    let b_res = b.result(None, &c, "build", vec![statuses[0].clone()]);
    let l_res = l.result(None, &c, "lint", vec![statuses[1].clone()]);
    let mut all = Recorder::default();
    all.extend(b);
    all.extend(l);
    let full = all.result(None, &c, "all", statuses.clone());

    let got = vec![
        (
            Stage::Build,
            Some(Got {
                result: b_res,
                clean: true,
            }),
        ),
        (
            Stage::Lint,
            Some(Got {
                result: l_res,
                clean: true,
            }),
        ),
        (Stage::Test, None),
        (Stage::Device, None),
    ];
    let merged = store::merge(&order, sha, got, &out());
    assert_eq!(merged.context, full.context);
    assert_eq!(merged.checks, full.checks);
    assert_eq!(merged.failures, full.failures);
    assert_eq!(merged.failure_count, full.failure_count);
    assert_eq!(merged.leaky, full.leaky);
    assert_eq!(merged.passed, full.passed);
    assert_eq!(merged.markers, full.markers);
    assert_eq!(merged.fix_checks, full.fix_checks);
    assert_eq!(merged.load_at_start, full.load_at_start);
    assert_eq!(merged.tested_sha, sha);
    assert_eq!(merged.stage, "all");
    assert_eq!(merged.stages, statuses);
}

const DEFAULT_ORDER: [Stage; 4] = crate::pipeline::verify_config::DEFAULT_STAGE_ORDER;

#[test]
fn a_stage_without_a_result_fails_the_summary() {
    let sha = "abc123";
    let (b, _) = build_and_lint();
    let b_res = b.result(
        None,
        &common(sha),
        "build",
        vec![status(Stage::Build, "pass", 4)],
    );
    let got = vec![
        (
            Stage::Build,
            Some(Got {
                result: b_res,
                clean: true,
            }),
        ),
        (Stage::Lint, None),
        (Stage::Test, None),
        (Stage::Device, None),
    ];
    let merged = store::merge(&DEFAULT_ORDER, sha, got, &out());
    assert!(!merged.passed);
    assert_eq!(
        merged.failures,
        s(&["verify: stage lint has no result for abc123"])
    );
    assert_eq!(merged.tested_sha, "");
    let st: Vec<&str> = merged.stages.iter().map(|s| s.status.as_str()).collect();
    assert_eq!(st, ["pass", "fail", "not_run", "not_run"]);
    assert!(merged.context.starts_with(
        "FAIL:\n[verify: stage lint has no result for abc123 (0 s)] no lint result was recorded"
    ));
}

#[test]
fn an_unclean_stage_clears_tested_sha() {
    let sha = "abc123";
    let mut got = Vec::new();
    for (i, st) in DEFAULT_ORDER.iter().enumerate() {
        let mut r = Recorder::default();
        r.pass(&format!("check {i}"), "ok", 1);
        let res = r.result(
            None,
            &common(sha),
            st.as_str(),
            vec![status(*st, "pass", 1)],
        );
        got.push((
            *st,
            Some(Got {
                result: res,
                clean: i != 2,
            }),
        ));
    }
    let merged = store::merge(&DEFAULT_ORDER, sha, got, &out());
    assert!(merged.passed);
    assert_eq!(merged.tested_sha, "");
    assert_eq!(
        merged.context,
        "PASS: check 0 (1 s), check 1 (1 s), check 2 (1 s), check 3 (1 s)."
    );
}

#[test]
fn a_skipped_run_keeps_its_message_in_the_summary() {
    let sha = "abc123";
    let got: Vec<(Stage, Option<Got>)> = DEFAULT_ORDER
        .iter()
        .map(|st| {
            let res = Recorder::default().result(
                Some("no code changed"),
                &common(sha),
                st.as_str(),
                vec![status(*st, "pass", 0)],
            );
            (
                *st,
                Some(Got {
                    result: res,
                    clean: true,
                }),
            )
        })
        .collect();
    let merged = store::merge(&DEFAULT_ORDER, sha, got, &out());
    assert_eq!(merged.context, "PASS: no code changed");
    assert!(merged.passed);
}

#[test]
fn the_store_keeps_each_stage_and_prunes_old_commits() {
    let d = tempfile::tempdir().unwrap();
    let st = Store::at(d.path().join("conductor-verify"));
    let (b, _) = build_and_lint();
    let res = b.result(None, &common("c0"), "build", Vec::new());
    st.write("c0", Stage::Build, &res, true, None).unwrap();
    let back = st
        .read("c0", Stage::Build)
        .expect("a record")
        .expect("readable");
    assert!(back.clean);
    assert_eq!(back.result.checks, res.checks);
    assert!(st.read("c0", Stage::Lint).is_none());
    assert!(st.write("", Stage::Build, &res, true, None).is_err());
    for i in 1..=store::KEEP + 3 {
        st.write(&format!("c{i}"), Stage::Build, &res, false, None)
            .unwrap();
    }
    let dirs = std::fs::read_dir(d.path().join("conductor-verify"))
        .unwrap()
        .count();
    assert!(dirs <= store::KEEP, "{dirs} commits kept");
    let newest = format!("c{}", store::KEEP + 3);
    assert!(st.read(&newest, Stage::Build).is_some());
}

#[test]
fn prior_contexts_give_the_last_verify_stage_entry() {
    let prior = json!([
        {"step": "verify-lint", "structured_output": "{\"stage\":\"lint\",\"n\":1}"},
        {"step": "verify-build", "structured_output": {"stage": "build"}},
        {"step": "verify-lint", "structured_output": "{\"stage\":\"lint\",\"n\":2}"},
        {"step": "verify-test", "structured_output": "not json"}
    ])
    .to_string();
    let lint = store::prior_result(&prior, Stage::Lint).unwrap().unwrap();
    assert_eq!(lint["n"], 2);
    let build = store::prior_result(&prior, Stage::Build).unwrap().unwrap();
    assert_eq!(build["stage"], "build");
    assert!(store::prior_result(&prior, Stage::Test).unwrap().is_err());
    assert!(store::prior_result(&prior, Stage::Device).is_none());
    assert!(store::prior_result("", Stage::Lint).is_none());
}

/// A `verify-<stage>` entry of `PRIOR_CONTEXTS` holding `r`, as the engine records a stage step.
fn stage_entry(stage: Stage, r: &VerifyResult) -> Value {
    json!({"step": format!("verify-{stage}"), "iteration": 0, "context": r.context,
           "structured_output": serde_json::to_string(r).unwrap()})
}

/// A stage result with one check named `name` that passes or fails.
fn one_check(sha: &str, stage: Stage, name: &str, pass: bool) -> VerifyResult {
    let mut r = Recorder::default();
    if pass {
        r.pass(name, "ok", 1);
    } else {
        r.fail(name, "broke", 1, "broke", &[]);
    }
    let st = if pass { "pass" } else { "fail" };
    r.result(
        None,
        &common(sha),
        stage.as_str(),
        vec![status(stage, st, 1)],
    )
}

/// `--summary`'s merge from `PRIOR_CONTEXTS` through the production composition, with no store.
fn summarize_prior(prior: &str, config_order: &[Stage], sha: &str) -> VerifyResult {
    store::merge_round(
        prior,
        config_order,
        sha,
        &out(),
        |_, v| {
            Ok(Got {
                result: serde_json::from_value(v).unwrap(),
                clean: true,
            })
        },
        |_| None,
    )
    .unwrap()
}

#[test]
fn a_stage_result_from_an_earlier_round_does_not_count() {
    let sha = "abc123";
    // Round 1: every stage passed, so the summary passed.
    let mut prior = vec![
        stage_entry(Stage::Build, &one_check(sha, Stage::Build, "build", true)),
        stage_entry(Stage::Lint, &one_check(sha, Stage::Lint, "clippy", true)),
        stage_entry(Stage::Test, &one_check(sha, Stage::Test, "nextest", true)),
        stage_entry(
            Stage::Device,
            &one_check(sha, Stage::Device, "ui tests", true),
        ),
    ];
    prior.push(json!({"step": "verify", "structured_output": "{\"passed\": false}"}));
    // Round 2: build passed and lint failed, so test and device didn't run.
    prior.push(json!({"step": "fix-verify", "structured_output": null}));
    prior.push(stage_entry(
        Stage::Build,
        &one_check(sha, Stage::Build, "build", true),
    ));
    prior.push(stage_entry(
        Stage::Lint,
        &one_check(sha, Stage::Lint, "clippy", false),
    ));
    let prior = Value::Array(prior).to_string();

    assert!(store::prior_result(&prior, Stage::Device).is_none());
    assert!(store::prior_result(&prior, Stage::Test).is_none());
    let merged = summarize_prior(&prior, &DEFAULT_ORDER, sha);
    assert!(!merged.passed);
    assert_eq!(merged.failures, s(&["clippy"]));
    let st: Vec<(Stage, &str)> = merged
        .stages
        .iter()
        .map(|s| (s.stage, s.status.as_str()))
        .collect();
    assert_eq!(
        st,
        [
            (Stage::Build, "pass"),
            (Stage::Lint, "fail"),
            (Stage::Test, "not_run"),
            (Stage::Device, "not_run"),
        ]
    );
    let names: Vec<&str> = merged.checks.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["build", "clippy"]);
}

#[test]
fn the_round_is_merged_in_the_order_it_ran_not_the_configured_one() {
    let sha = "abc123";
    // verify.wf runs build first; a repo's [stages] order says lint first.
    let lint_first = [Stage::Lint, Stage::Build, Stage::Test, Stage::Device];
    let prior = Value::Array(vec![stage_entry(
        Stage::Build,
        &one_check(sha, Stage::Build, "build", false),
    )])
    .to_string();
    assert_eq!(
        store::round_order(&prior, &lint_first).unwrap(),
        [Stage::Build, Stage::Lint, Stage::Test, Stage::Device]
    );
    let merged = summarize_prior(&prior, &lint_first, sha);
    // The build's failure, not "lint has no result".
    assert_eq!(merged.failures, s(&["build"]));
    let st: Vec<&str> = merged.stages.iter().map(|s| s.status.as_str()).collect();
    assert_eq!(st, ["fail", "not_run", "not_run", "not_run"]);

    // Build passed and lint failed: both count.
    let prior = Value::Array(vec![
        stage_entry(Stage::Build, &one_check(sha, Stage::Build, "build", true)),
        stage_entry(Stage::Lint, &one_check(sha, Stage::Lint, "clippy", false)),
    ])
    .to_string();
    let merged = summarize_prior(&prior, &lint_first, sha);
    assert_eq!(merged.failures, s(&["clippy"]));
    let names: Vec<&str> = merged.checks.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["build", "clippy"]);
}

#[test]
fn without_a_stage_entry_in_the_round_the_configured_order_and_the_records_apply() {
    let order = [Stage::Lint, Stage::Build, Stage::Test, Stage::Device];
    assert!(store::round_order("", &order).is_none());
    assert!(store::round_order("not json", &order).is_none());
    // Stage entries before the last `verify` belong to an earlier round.
    let prior = json!([
        {"step": "verify-build", "structured_output": "{}"},
        {"step": "verify", "structured_output": "{}"},
        {"step": "verify-next", "structured_output": "{}"}
    ])
    .to_string();
    assert!(store::round_order(&prior, &order).is_none());
    assert!(store::prior_result(&prior, Stage::Build).is_none());
}

// --- schema ---------------------------------------------------------------------------------

fn source() -> ScriptSource {
    ScriptSource {
        shown: ".conductor/scripts/verify.py".to_string(),
        layer: "repo".to_string(),
        path: None,
    }
}

fn good() -> Value {
    json!({
        "markers": [],
        "context": "PASS: x (1 s).",
        "passed": true,
        "checks": [{"name": "x", "status": "pass", "summary": "ok", "seconds": 1}],
        "failures": [],
        "failure_count": 0,
        "stage": "lint",
        "stages": [{"stage": "lint", "status": "pass", "seconds": 1}],
        "extra": "allowed"
    })
}

#[test]
fn a_result_of_the_runner_fits_the_schema() {
    let mut r = Recorder::default();
    r.pass("cargo build", "ok", 1);
    r.fail("t", "x", 2, "d", &[]);
    let res = r.result(
        None,
        &common("abc"),
        "build",
        vec![status(Stage::Build, "fail", 3)],
    );
    let v = serde_json::to_value(&res).unwrap();
    assert_eq!(schema::validate(&v), Ok(()));
    assert_eq!(schema::validate(&good()), Ok(()));
}

#[test]
fn a_misfit_names_the_first_field_that_doesnt_fit() {
    let cases: Vec<(&str, Value, &str)> = vec![
        (
            "/checks/0/status",
            json!("ok"),
            "checks[0].status must be one of pass, fail, skipped",
        ),
        (
            "/checks/0/seconds",
            json!(-1),
            "checks[0].seconds must be a whole number, 0 or more",
        ),
        ("/passed", json!("yes"), "passed must be true or false"),
        ("/failures", json!("x"), "failures must be an array"),
        ("/markers", json!([1]), "markers[0] must be a string"),
        (
            "/stage",
            json!("everything"),
            "stage must be one of lint, build, test, device, all",
        ),
        (
            "/stages/0/status",
            json!("skipped"),
            "stages[0].status must be one of pass, fail, not_run, deferred, on_base",
        ),
    ];
    for (ptr, val, want) in cases {
        let mut v = good();
        *v.pointer_mut(ptr).unwrap() = val;
        let m = schema::validate(&v).unwrap_err();
        assert_eq!(m.to_string(), want);
        let msg = schema::misfit_message(&source(), &m, "verify-lint", Some(Stage::Lint));
        assert_eq!(
            msg,
            format!("verify result from .conductor/scripts/verify.py (repo layer) does not fit pipeline/verify-result.schema.json: {want}")
        );
    }
    let mut v = good();
    v.as_object_mut().unwrap().remove("context");
    assert_eq!(
        schema::validate(&v).unwrap_err().to_string(),
        "context is missing"
    );
    let mut v = good();
    v["checks"][0].as_object_mut().unwrap().remove("summary");
    assert_eq!(
        schema::validate(&v).unwrap_err().to_string(),
        "checks[0].summary is missing"
    );
}

#[test]
fn a_result_without_its_stage_says_how_to_fix_the_script() {
    let mut v = good();
    v.as_object_mut().unwrap().remove("stage");
    assert_eq!(schema::validate(&v), Err(Misfit::NoStage));
    let msg = schema::check_result(&v, &source(), "verify-lint", Some(Stage::Lint)).unwrap_err();
    assert_eq!(
        msg,
        "verify result from .conductor/scripts/verify.py (repo layer) has no stage but verify-lint asked for \"lint\": the script doesn't know about stages and may have run every check. Pass VERIFY_STAGE / --stage through to conductor pipeline verify, or set \"stage\" in its result."
    );
    let mut v = good();
    v["stage"] = json!("all");
    let msg = schema::check_result(&v, &source(), "verify-build", Some(Stage::Build)).unwrap_err();
    assert!(
        msg.contains(
            "has stage \"all\" but verify-build asked for \"build\": the script ran every check."
        ),
        "{msg}"
    );
    let msg =
        schema::check_result(&good(), &source(), "verify-build", Some(Stage::Build)).unwrap_err();
    assert!(msg.contains("has stage \"lint\" but verify-build asked for \"build\": the script ran another stage's checks."), "{msg}");
    assert_eq!(
        schema::check_result(&good(), &source(), "verify-lint", Some(Stage::Lint)),
        Ok(())
    );
}

#[test]
fn the_schema_file_and_the_validator_agree() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(schema::SCHEMA_PATH);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let v: Value = serde_json::from_str(&text).expect("the schema is JSON");
    let required: Vec<&str> = v["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap())
        .collect();
    let props = v["properties"].as_object().unwrap();
    assert_eq!(
        props.len(),
        schema::FIELDS.len(),
        "the schema's properties and FIELDS"
    );
    for (name, req, ty) in schema::FIELDS {
        assert_eq!(required.contains(name), *req, "{name} required");
        assert_eq!(props[*name]["type"], ty.json_type(), "{name} type");
    }
    let strs = |x: &Value| -> Vec<String> {
        x.as_array()
            .unwrap()
            .iter()
            .map(|e| e.as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(strs(&props["stage"]["enum"]), s(schema::STAGE_NAMES));
    assert_eq!(
        strs(&props["checks"]["items"]["properties"]["status"]["enum"]),
        s(schema::CHECK_STATUSES)
    );
    assert_eq!(
        strs(&props["stages"]["items"]["properties"]["status"]["enum"]),
        s(schema::STAGE_STATUSES)
    );
    assert_eq!(
        strs(&props["stages"]["items"]["properties"]["stage"]["enum"]),
        s(&schema::STAGE_NAMES[..4])
    );
    assert_eq!(
        strs(&props["checks"]["items"]["required"]),
        s(&["name", "status", "summary", "seconds"])
    );
}

#[test]
fn find_script_takes_the_exact_name_or_one_script_ending() {
    let d = tempfile::tempdir().unwrap();
    let scripts = d.path().join(".conductor/scripts");
    std::fs::create_dir_all(&scripts).unwrap();
    std::fs::write(scripts.join("verify.py"), "").unwrap();
    // Only when neither layer variable is set does it look in the repo's own scripts.
    if std::env::var_os("CONDUCTOR_PIPELINE_REPO").is_none()
        && std::env::var_os("CONDUCTOR_PIPELINE_BASE").is_none()
    {
        let src = schema::find_script(&HOST, "verify", d.path()).unwrap();
        assert_eq!(src.shown, ".conductor/scripts/verify.py");
        assert_eq!(src.layer, "repo");
        assert_eq!(src.describe(), ".conductor/scripts/verify.py (repo layer)");
        std::fs::write(scripts.join("verify.sh"), "").unwrap();
        let e = schema::find_script(&HOST, "verify", d.path()).unwrap_err();
        assert!(e.contains("matches more than one file"), "{e}");
        assert!(schema::find_script(&HOST, "absent", d.path()).is_err());
    }
}

#[test]
fn find_script_in_matches_an_added_extension_only_when_listed() {
    let d = tempfile::tempdir().unwrap();
    let (repo, base) = (d.path().join("repo"), d.path().join("base"));
    for dir in [&repo, &base] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(repo.join("verify.kts"), "").unwrap();
    std::fs::write(base.join("verify.sh"), "").unwrap();
    let dirs = [(repo.clone(), "repo"), (base.clone(), "base")];
    let find = |extensions: &ScriptExtensions| {
        schema::find_script_in("verify", d.path(), &dirs, extensions)
            .unwrap()
            .path
            .unwrap()
    };
    let kts = ScriptExtensions::with_extras(["kts"]).unwrap();
    assert_eq!(find(&kts), repo.join("verify.kts"));
    assert_eq!(find(&ScriptExtensions::default()), base.join("verify.sh"));
}

#[test]
fn effective_extensions_says_why_a_source_was_passed_over() {
    let d = tempfile::tempdir().unwrap();
    let (ext, why) = schema::effective_extensions(&HOST, Some("kts".into()), d.path());
    assert!(ext.contains("kts") && why.is_none());
    let (ext, why) = schema::effective_extensions(&HOST, Some("bad/ext".into()), d.path());
    assert!(!ext.contains("kts"));
    let why = why.unwrap();
    assert!(
        why.contains("RUNKON_SCRIPT_EXTENSIONS") && why.contains("bad/ext"),
        "{why}"
    );
}

// --- tripwire -------------------------------------------------------------------------------

fn reading(pairs: &[(&str, &str)]) -> tripwire::Reading {
    pairs
        .iter()
        .map(|(t, v)| (t.to_string(), v.to_string()))
        .collect()
}

#[test]
fn schema_changes_name_each_store_that_moved() {
    let before = reading(&[
        ("_conductor_meta", "80"),
        ("runkon_queue_schema_versions", "7"),
    ]);
    let after = reading(&[
        ("_conductor_meta", "81"),
        ("runkon_queue_schema_versions", "7"),
        ("runkon_pool_schema_versions", "2"),
    ]);
    assert_eq!(
        tripwire::schema_changes(&before, &after),
        "conductor schema 80 to 81, runkon-pool schema none to 2"
    );
    assert!(tripwire::compare(&before, Ok(before.clone())).is_none());
    let (summary, detail) = tripwire::compare(&before, Ok(after)).unwrap();
    assert!(summary.starts_with(
        "the real conductor database changed during verify: conductor schema 80 to 81"
    ));
    assert!(detail.contains("migrated it"));
    let (summary, _) = tripwire::compare(&before, Err("locked".to_string())).unwrap();
    assert!(
        summary.contains("can't be read any more (locked)"),
        "{summary}"
    );
}

#[test]
fn record_result_refuses_input_that_is_not_json() {
    let dir = tempfile::tempdir().unwrap();
    let err = super::record_result(&HOST, dir.path(), "not json", None, None, false).unwrap_err();
    assert!(err.contains("is not JSON"), "{err}");
}

#[test]
fn record_result_refuses_json_that_misses_the_schema() {
    let dir = tempfile::tempdir().unwrap();
    let err =
        super::record_result(&HOST, dir.path(), "{}", None, Some("verify"), false).unwrap_err();
    assert!(err.contains("verify"), "{err}");
}

// --- [path_tests] (#4204) -----------------------------------------------------------------

#[test]
fn nextest_args_add_the_filter_and_fail_an_empty_selection() {
    let feats = vec!["--features".to_string(), "core/x".to_string()];
    // #4205: --workspace with the workspace features, the crate chosen by -E package(<crate>).
    assert_eq!(
        super::nextest_args("core", None, feats.clone(), false),
        vec![
            "nextest",
            "run",
            "--workspace",
            "--no-fail-fast",
            "--no-tests=pass",
            "--features",
            "core/x",
            "-E",
            "package(core)"
        ]
    );
    assert_eq!(
        super::nextest_args("core", Some("test(a) | binary(b)"), feats.clone(), false),
        vec![
            "nextest",
            "run",
            "--workspace",
            "--no-fail-fast",
            "--no-tests=fail",
            "--features",
            "core/x",
            "-E",
            "package(core) & (test(a) | binary(b))"
        ]
    );
    assert_eq!(
        super::nextest_args("core", None, Vec::new(), false),
        vec![
            "nextest",
            "run",
            "--workspace",
            "--no-fail-fast",
            "--no-tests=pass",
            "-E",
            "package(core)"
        ]
    );
}

#[test]
fn nextest_rerun_args_use_the_workspace_recipe_with_no_retries() {
    let feats = vec!["--features".to_string(), "core/x".to_string()];
    assert_eq!(
        super::nextest_args("core", Some("test(a)"), feats.clone(), true),
        vec![
            "nextest",
            "run",
            "--workspace",
            "--no-fail-fast",
            "--retries",
            "0",
            "--features",
            "core/x",
            "-E",
            "package(core) & (test(a))"
        ]
    );
    assert_eq!(
        super::workspace_cargo(&["test"], &["--no-run"], feats),
        vec!["test", "--workspace", "--no-run", "--features", "core/x"]
    );
    assert_eq!(
        super::workspace_cargo(&["test"], &[], Vec::new()),
        vec!["test", "--workspace"]
    );
}

// --- compiling fewer times (#4205) ----------------------------------------------------------

#[test]
fn package_filter_ands_the_filter_with_the_crate() {
    assert_eq!(super::package_filter("a-b", None), "package(a-b)");
    assert_eq!(
        super::package_filter("a", Some("test(x) | test(y)")),
        "package(a) & (test(x) | test(y))"
    );
}

#[test]
fn cargo_run_bin_args_build_the_bin_a_cargo_run_conductor_runs() {
    let bin = |c: &str| {
        let words: Vec<&str> = c.split_whitespace().collect();
        super::cargo_run_bin_args(&s(&words))
    };
    assert_eq!(
        bin("cargo run -q --bin conductor --"),
        Some(s(&["--bin", "conductor"]))
    );
    assert_eq!(
        bin("cargo run -p foo --bin bar --"),
        Some(s(&["-p", "foo", "--bin", "bar"]))
    );
    assert_eq!(
        bin("cargo run --release --bin=bar -- --bin ignored"),
        Some(s(&["--release", "--bin=bar"]))
    );
    // An installed conductor, or cargo run without one binary: nothing to build.
    assert_eq!(bin("conductor"), None);
    assert_eq!(bin("cargo run --"), None);
    assert_eq!(bin("cargo build --bin conductor"), None);
    assert_eq!(bin("cargo run --bin"), None);
}

#[test]
fn filtered_summary_names_the_filter() {
    assert_eq!(super::filtered_summary("12 passed", None), "12 passed");
    assert_eq!(
        super::filtered_summary("12 passed", Some("binary(cli_tests)")),
        "12 passed (filtered: -E 'binary(cli_tests)')"
    );
}

// --- skipping a stage whose files haven't changed (#4116) ---------------------------------

use super::memo::{self, DeciderInputs, Memo};
use crate::pipeline::verify_config::{CommandSettings, TestWhen, VerifyConfig};

fn tw(paths: &[&str], stage: Stage) -> TestWhen {
    TestWhen {
        paths: s(paths),
        run: "./x.sh".to_string(),
        repeat: 1,
        stage,
        reader: None,
        timeout: None,
        run_early: None,
    }
}

/// The stages of `[lint, build, test, device]` that cover `path`.
fn covering(path: &str, cfg: &VerifyConfig) -> Vec<Stage> {
    DEFAULT_ORDER
        .iter()
        .copied()
        .filter(|st| memo::covers(*st, path, cfg))
        .collect()
}

#[test]
fn what_each_stage_covers_in_cargo_mode() {
    let cfg = VerifyConfig {
        test_when: vec![tw(&["ios/"], Stage::Device), tw(&["docs/**"], Stage::Test)],
        ..VerifyConfig::default()
    };
    let code = [Stage::Build, Stage::Lint, Stage::Test];
    assert_eq!(covering("conductor-core/src/a.rs", &cfg), code);
    assert_eq!(covering("Cargo.lock", &cfg), code);
    assert_eq!(covering(".conductor/workflows/x.wf", &cfg), code);
    // A file no rule mentions runs every stage.
    assert_eq!(covering("notes.txt", &cfg), DEFAULT_ORDER);
    assert_eq!(covering("scripts/x.sh", &cfg), DEFAULT_ORDER);
    // Markdown is mentioned: nothing, unless an entry names it.
    assert!(covering("README.md", &cfg).is_empty());
    assert_eq!(covering("docs/guide.md", &cfg), [Stage::Test]);
    assert_eq!(covering("ios/App.swift", &cfg), [Stage::Device]);
}

#[test]
fn what_each_stage_covers_in_command_mode() {
    let mut cfg = VerifyConfig {
        commands: Some(CommandSettings {
            test: s(&["make test"]),
            ..CommandSettings::default()
        }),
        test_when: vec![tw(&["ios/"], Stage::Device)],
        ..VerifyConfig::default()
    };
    let code = [Stage::Build, Stage::Lint, Stage::Test];
    assert_eq!(covering("src/x.c", &cfg), code);
    assert_eq!(covering(".conductor/verify.toml", &cfg), code);
    assert!(covering("README.md", &cfg).is_empty());
    // An ios/ file is code too in command mode.
    assert_eq!(covering("ios/App.swift", &cfg), DEFAULT_ORDER);
    // With device commands, the device stage covers code as well.
    cfg.commands.as_mut().unwrap().device = s(&["./sim.sh"]);
    assert_eq!(covering("src/x.c", &cfg), DEFAULT_ORDER);
}

#[test]
fn device_paths_narrow_the_code_the_device_stage_covers() {
    let mut cfg = VerifyConfig {
        commands: Some(CommandSettings {
            test: s(&["make test"]),
            device: s(&["./sim.sh"]),
            device_paths: s(&["ios/App/**"]),
            ..CommandSettings::default()
        }),
        test_when: vec![tw(&["ios/Snapshots/"], Stage::Device)],
        ..VerifyConfig::default()
    };
    let code = [Stage::Build, Stage::Lint, Stage::Test];
    // Code outside the globs: not the device stage's.
    assert_eq!(covering("src/x.c", &cfg), code);
    assert_eq!(covering("ios/MacTests/FooTests.swift", &cfg), code);
    // Code inside them, and the paths of a `stage = "device"` entry: the device stage's.
    assert_eq!(covering("ios/App/Card.swift", &cfg), DEFAULT_ORDER);
    assert!(covering("ios/Snapshots/a.png", &cfg).contains(&Stage::Device));
    assert_eq!(memo::covers_key(Stage::Device, &cfg), "ios/App/**");
    assert_eq!(memo::covers_key(Stage::Test, &cfg), "");
    // Without the setting, all code, and the key of a memo kept before it existed.
    cfg.commands.as_mut().unwrap().device_paths.clear();
    assert_eq!(covering("src/x.c", &cfg), DEFAULT_ORDER);
    assert_eq!(memo::covers_key(Stage::Device, &cfg), "");
    let old: Memo =
        serde_json::from_str(r#"{"passed_on":"abc","deciders":"d","plan_key":"k"}"#).unwrap();
    assert_eq!(old.covers_key, "");
}

#[test]
fn last_pass_covering_skips_a_pass_kept_under_other_device_paths() {
    let sc = Scratch::new();
    sc.run(Stage::Device);
    let rec = sc.record(Stage::Device);
    let d = tempfile::tempdir().unwrap();
    let st = Store::at(d.path().to_path_buf());
    let kept = |sha: &str, covers_key: &str| {
        let m = Memo {
            covers_key: covers_key.to_string(),
            passed_on: sha.to_string(),
            ..rec.memo.clone().unwrap()
        };
        st.write(sha, Stage::Device, &rec.result, true, Some(&m))
            .unwrap();
    };
    let older = "1".repeat(40);
    kept(&older, "ios/App/**");
    std::thread::sleep(Duration::from_millis(20));
    let newer = "2".repeat(40);
    kept(&newer, "ios/**");
    assert_eq!(memo::last_pass(&st, Stage::Device), Some(newer.clone()));
    assert_eq!(
        memo::last_pass_covering(&st, Stage::Device, "ios/**"),
        Some(newer)
    );
    assert_eq!(
        memo::last_pass_covering(&st, Stage::Device, "ios/App/**"),
        Some(older)
    );
    assert_eq!(memo::last_pass_covering(&st, Stage::Device, ""), None);
}

#[test]
fn deciders_change_with_the_version_the_base_the_config_and_the_scripts() {
    let d = tempfile::tempdir().unwrap();
    let config = d.path().join("verify.toml");
    std::fs::write(&config, "[commands]\n").unwrap();
    let scripts = d.path().join("scripts");
    std::fs::create_dir_all(&scripts).unwrap();
    std::fs::write(scripts.join("verify.sh"), "echo 1\n").unwrap();
    let inputs = DeciderInputs {
        version: "0.39.0".to_string(),
        config: config.clone(),
        script_dirs: vec![scripts.clone()],
        base: Some("/bases/0.38.0".to_string()),
        pin: d.path().join("pipeline.toml"),
    };
    let first = memo::deciders(&inputs);
    assert_eq!(first, memo::deciders(&inputs));
    let mut other = inputs.clone();
    other.version = "0.39.1".to_string();
    assert_ne!(memo::deciders(&other), first, "version");
    let mut other = inputs.clone();
    other.base = Some("/bases/0.39.0".to_string());
    assert_ne!(memo::deciders(&other), first, "base");
    std::fs::write(d.path().join("pipeline.toml"), "version = \"0.39.0\"\n").unwrap();
    let pinned = memo::deciders(&inputs);
    assert_ne!(pinned, first, "pin");
    std::fs::write(&config, "[commands]\ntest = []\n").unwrap();
    let configured = memo::deciders(&inputs);
    assert_ne!(configured, pinned, "config");
    std::fs::create_dir_all(scripts.join("lib")).unwrap();
    std::fs::write(scripts.join("lib/x.sh"), "").unwrap();
    assert_ne!(memo::deciders(&inputs), configured, "a new script");
}

#[test]
fn an_old_record_without_a_memo_still_reads() {
    let d = tempfile::tempdir().unwrap();
    let st = Store::at(d.path().to_path_buf());
    let res = Recorder::default().result(None, &common("c0"), "build", Vec::new());
    let old = json!({"result": res, "clean": true, "recorded_at": "2026-12-01T00:00:00+00:00"});
    std::fs::create_dir_all(d.path().join("c0")).unwrap();
    std::fs::write(d.path().join("c0/build.json"), old.to_string()).unwrap();
    let rec = st.read("c0", Stage::Build).unwrap().unwrap();
    assert!(rec.memo.is_none());
    let back = serde_json::to_value(&rec).unwrap();
    assert!(back.get("memo").is_none(), "{back}");
}

#[test]
fn records_are_listed_newest_first_by_recorded_at() {
    let d = tempfile::tempdir().unwrap();
    let st = Store::at(d.path().to_path_buf());
    let res = Recorder::default().result(None, &common("x"), "lint", Vec::new());
    for (sha, at) in [
        ("b", "2026-12-02T00:00:00+00:00"),
        ("c", "2026-12-01T00:00:00+00:00"),
        ("a", "2026-12-03T00:00:00+00:00"),
    ] {
        let rec = json!({"result": &res, "clean": true, "recorded_at": at});
        std::fs::create_dir_all(d.path().join(sha)).unwrap();
        std::fs::write(d.path().join(sha).join("lint.json"), rec.to_string()).unwrap();
    }
    let order: Vec<String> = st
        .records(Stage::Lint)
        .into_iter()
        .map(|(sha, _)| sha)
        .collect();
    assert_eq!(order, s(&["a", "b", "c"]));
    assert!(st.records(Stage::Test).is_empty());
}

#[test]
fn the_merge_carries_a_skipped_stages_commit() {
    let sha = "abc123";
    let got: Vec<(Stage, Option<Got>)> = DEFAULT_ORDER
        .iter()
        .map(|st| {
            let mut r = Recorder::default();
            r.pass(&format!("{st} check"), "ok", 0);
            let mut status = status(*st, "pass", 0);
            if *st == Stage::Device {
                status.note = Some(memo::skip_note("0123456789abcdef"));
                status.passed_on = Some("0123456789abcdef".to_string());
            }
            let res = r.result(None, &common(sha), st.as_str(), vec![status]);
            (
                *st,
                Some(Got {
                    result: res,
                    clean: true,
                }),
            )
        })
        .collect();
    let merged = store::merge(&DEFAULT_ORDER, sha, got, &out());
    let device = merged
        .stages
        .iter()
        .find(|s| s.stage == Stage::Device)
        .unwrap();
    assert_eq!(device.passed_on.as_deref(), Some("0123456789abcdef"));
    assert_eq!(
        device.note.as_deref(),
        Some("skipped: files unchanged since it passed at 0123456789ab")
    );
    assert!(merged.stages[0].passed_on.is_none());
    // It fits the schema.
    let v = serde_json::to_value(&merged).unwrap();
    assert_eq!(schema::check_result(&v, &source(), "verify", None), Ok(()));
    let mut bad = v.clone();
    bad["stages"][3]["passed_on"] = json!(3);
    assert!(schema::check_result(&bad, &source(), "verify", None).is_err());
}

/// A scratch repo: `main` with `src/x.c`, `ios/a.swift`, `README.md` and a command-mode
/// `.conductor/verify.toml` whose checks append their name to a log outside the repo; then a
/// `feat` branch whose first commit changes `ios/a.swift`.
pub(super) struct Scratch {
    _dir: tempfile::TempDir,
    pub(super) repo: PathBuf,
    log: PathBuf,
    /// Its existence fails the device check.
    pub(super) fail_flag: PathBuf,
}

const SCRATCH_CONFIG: &str = r#"[commands]
lint = ["echo lint >> LOG"]
test = ["echo test >> LOG"]

[[test_when]]
paths = ["ios/"]
run = "echo device >> LOG; test ! -e FLAG"
stage = "device"
"#;

impl Scratch {
    pub(super) fn new() -> Scratch {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let log = dir.path().join("checks.log");
        let fail_flag = dir.path().join("fail");
        std::fs::create_dir_all(&repo).unwrap();
        let sc = Scratch {
            _dir: dir,
            repo,
            log,
            fail_flag,
        };
        sc.git(&["init", "-q", "-b", "main"]);
        sc.write(".conductor/verify.toml", &sc.config_text(""));
        sc.write("src/x.c", "int x;\n");
        sc.write("ios/a.swift", "let a = 1\n");
        sc.write("README.md", "# r\n");
        sc.commit("base");
        sc.git(&["checkout", "-q", "-b", "feat"]);
        sc.write("ios/a.swift", "let a = 2\n");
        sc.commit("ios change");
        sc
    }

    pub(super) fn config_text(&self, extra: &str) -> String {
        SCRATCH_CONFIG
            .replace("LOG", &self.log.display().to_string())
            .replace("FLAG", &self.fail_flag.display().to_string())
            + extra
    }

    pub(super) fn git(&self, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .current_dir(&self.repo)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    pub(super) fn write(&self, rel: &str, text: &str) {
        let p = self.repo.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    pub(super) fn commit(&self, msg: &str) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", msg]);
        self.head()
    }

    pub(super) fn head(&self) -> String {
        self.git(&["rev-parse", "HEAD"])
    }

    pub(super) fn run(&self, stage: Stage) -> VerifyResult {
        self.run_with(stage, false)
    }

    /// `--stage device --defer` (#4117).
    fn defer(&self) -> VerifyResult {
        self.run_with(Stage::Device, true)
    }

    fn run_with(&self, stage: Stage, defer: bool) -> VerifyResult {
        self.run_opts(stage, defer, false)
    }

    /// `--stage device --early` (#4470).
    fn early(&self) -> VerifyResult {
        self.run_opts(Stage::Device, false, true)
    }

    fn run_opts(&self, stage: Stage, defer: bool, early: bool) -> VerifyResult {
        let opts = VerifyOptions {
            repo: self.repo.clone(),
            config: self.repo.join(".conductor/verify.toml"),
            config_display: ".conductor/verify.toml".to_string(),
            base: "main".to_string(),
            stage: Some(stage),
            summary: false,
            defer,
            early,
            device_on_base: false,
            before_pr: false,
            compute_places: ComputePlaces::of(2),
            passed_suites: None,
            run_id: None,
        };
        match run_verify_with(&HOST, &opts, Reporter::silent()) {
            VerifyOutcome::Result(r) => *r,
            other => panic!("verify ended {other:?}"),
        }
    }

    /// How many times check `name` ran.
    pub(super) fn ran(&self, name: &str) -> usize {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter(|l| *l == name)
            .count()
    }

    fn record(&self, stage: Stage) -> store::StageRecord {
        Store::open(&self.repo)
            .unwrap()
            .read(&self.head(), stage)
            .expect("a record")
            .expect("readable")
    }
}

fn passed_on(r: &VerifyResult) -> Option<&str> {
    r.stages.first().and_then(|s| s.passed_on.as_deref())
}

#[test]
fn a_fix_outside_a_device_checks_paths_skips_it_and_one_inside_runs_it() {
    let sc = Scratch::new();
    let a = sc.head();
    let r = sc.run(Stage::Device);
    assert!(r.passed, "{}", r.context);
    assert_eq!(sc.ran("device"), 1);
    assert_eq!(passed_on(&r), None);
    assert_eq!(r.tested_sha, a);
    assert_eq!(sc.record(Stage::Device).memo.unwrap().passed_on, a);

    sc.write("src/x.c", "int x = 1;\n");
    let b = sc.commit("src fix");
    let r = sc.run(Stage::Device);
    assert!(r.passed, "{}", r.context);
    assert_eq!(sc.ran("device"), 1, "skipped");
    assert_eq!(passed_on(&r), Some(a.as_str()));
    assert_eq!(r.tested_sha, b);
    assert!(r.checks[0]
        .summary
        .starts_with(&format!("passed at {}, files unchanged; ", &a[..12])));
    assert_eq!(r.checks[0].seconds, 0);
    // The skip is kept for b, still naming a.
    assert_eq!(sc.record(Stage::Device).memo.unwrap().passed_on, a);
    // A second skip on top of the first.
    sc.write("src/x.c", "int x = 2;\n");
    sc.commit("another src fix");
    let r = sc.run(Stage::Device);
    assert_eq!(sc.ran("device"), 1);
    assert_eq!(passed_on(&r), Some(a.as_str()));

    sc.write("ios/a.swift", "let a = 3\n");
    let c = sc.commit("ios fix");
    let r = sc.run(Stage::Device);
    assert!(r.passed, "{}", r.context);
    assert_eq!(sc.ran("device"), 2, "ran again");
    assert_eq!(passed_on(&r), None);
    assert_eq!(r.tested_sha, c);
}

#[test]
fn the_test_stage_reruns_on_a_code_change_while_device_skips() {
    let sc = Scratch::new();
    sc.run(Stage::Test);
    sc.run(Stage::Device);
    assert_eq!((sc.ran("test"), sc.ran("device")), (1, 1));
    sc.write("src/x.c", "int x = 1;\n");
    sc.commit("src fix");
    let t = sc.run(Stage::Test);
    let d = sc.run(Stage::Device);
    assert_eq!((sc.ran("test"), sc.ran("device")), (2, 1));
    assert_eq!(passed_on(&t), None);
    assert!(passed_on(&d).is_some());
    // Nothing changed since: both skip.
    sc.run(Stage::Test);
    sc.run(Stage::Device);
    assert_eq!((sc.ran("test"), sc.ran("device")), (2, 1));
}

#[test]
fn a_new_code_file_runs_lint_and_skips_device() {
    // In command mode every file outside .conductor/ that isn't Markdown is code, so a file no
    // rule mentions exists only in cargo mode (what_each_stage_covers_in_cargo_mode).
    let sc = Scratch::new();
    sc.run(Stage::Lint);
    sc.run(Stage::Device);
    sc.write("data/table.csv", "1,2\n");
    sc.commit("data");
    sc.run(Stage::Lint);
    sc.run(Stage::Device);
    // The csv is code in command mode: lint covers it, device doesn't.
    assert_eq!((sc.ran("lint"), sc.ran("device")), (2, 1));
}

#[test]
fn a_changed_verify_toml_or_script_runs_every_stage() {
    let sc = Scratch::new();
    sc.run(Stage::Lint);
    sc.run(Stage::Device);
    assert_eq!((sc.ran("lint"), sc.ran("device")), (1, 1));
    sc.write(".conductor/verify.toml", &sc.config_text("# changed\n"));
    sc.commit("config");
    sc.run(Stage::Lint);
    sc.run(Stage::Device);
    assert_eq!((sc.ran("lint"), sc.ran("device")), (2, 2));
    // Unchanged since: skipped.
    sc.run(Stage::Lint);
    sc.run(Stage::Device);
    assert_eq!((sc.ran("lint"), sc.ran("device")), (2, 2));
    sc.write(".conductor/scripts/verify.sh", "echo hi\n");
    sc.commit("script");
    sc.run(Stage::Lint);
    sc.run(Stage::Device);
    assert_eq!((sc.ran("lint"), sc.ran("device")), (3, 3));
}

#[test]
fn a_failure_is_never_remembered() {
    let sc = Scratch::new();
    std::fs::write(&sc.fail_flag, "").unwrap();
    let r = sc.run(Stage::Device);
    assert!(!r.passed);
    assert!(sc.record(Stage::Device).memo.is_none());
    std::fs::remove_file(&sc.fail_flag).unwrap();
    let r = sc.run(Stage::Device);
    assert!(r.passed, "{}", r.context);
    assert_eq!(sc.ran("device"), 2, "the failure didn't skip it");
    assert_eq!(passed_on(&r), None);
}

#[test]
fn a_dirty_pass_is_never_remembered() {
    let sc = Scratch::new();
    // A tracked file changed and not committed.
    sc.write("ios/a.swift", "let a = 9\n");
    let r = sc.run(Stage::Device);
    assert!(r.passed, "{}", r.context);
    assert_eq!(r.tested_sha, "");
    assert!(sc.record(Stage::Device).memo.is_none());
    sc.commit("ios");
    sc.run(Stage::Device);
    assert_eq!(sc.ran("device"), 2, "the dirty pass didn't skip it");

    // An untracked file the stage covers: the pass names HEAD but isn't remembered.
    sc.write("ios/new.swift", "let n = 1\n");
    let r = sc.run(Stage::Device);
    assert_eq!(r.tested_sha, sc.head());
    assert_eq!(sc.ran("device"), 3, "the untracked file is a change");
    assert!(sc.record(Stage::Device).memo.is_none());
}

#[test]
fn a_skip_on_a_dirty_tree_names_no_tested_commit() {
    let sc = Scratch::new();
    let a = sc.head();
    sc.run(Stage::Device);
    // README.md is tracked and covered by no stage.
    sc.write("README.md", "# changed\n");
    let r = sc.run(Stage::Device);
    assert!(r.passed);
    assert_eq!(sc.ran("device"), 1, "skipped");
    assert_eq!(passed_on(&r), Some(a.as_str()));
    assert_eq!(r.tested_sha, "");
    // The skip keeps the memo it stood on, which still names a.
    assert_eq!(sc.record(Stage::Device).memo.unwrap().passed_on, a);
    sc.git(&["checkout", "--", "README.md"]);
    let r = sc.run(Stage::Device);
    assert_eq!(sc.ran("device"), 1, "skipped");
    assert_eq!(r.tested_sha, a);
    // The summary names the commit once.
    assert_eq!(
        r.checks[0].summary.matches("files unchanged").count(),
        1,
        "{}",
        r.checks[0].summary
    );
}

/// A [`Scratch`] whose `[commands]` build, lint and test each log that they ran, with no
/// `[[test_when]]` entry: what merge-prepared's merged-build and verify run (#4595).
fn build_scratch() -> Scratch {
    let sc = Scratch::new();
    let log = sc.log.display().to_string();
    sc.write(
        ".conductor/verify.toml",
        &format!(
            "conductor = \"true\"\n[commands]\nbuild = {}\nlint = [{}]\ntest = [{}]\n",
            json!(format!("echo build >> {log}")),
            json!(format!("echo lint >> {log}")),
            json!(format!("echo test >> {log}"))
        ),
    );
    sc.commit("build config");
    sc
}

fn full_result(sc: &Scratch) -> VerifyResult {
    match verify_all(sc) {
        VerifyOutcome::Result(r) => *r,
        other => panic!("verify ended {other:?}"),
    }
}

#[test]
fn a_full_verify_after_a_build_stage_on_the_same_head_replays_the_build() {
    // merge-prepared's merged-build (`--stage build`), then its verify (every stage) on the same
    // clean merged head (#4595): the build is reported as passed there and doesn't run again.
    let sc = build_scratch();
    let head = sc.head();
    let built = sc.run(Stage::Build);
    assert!(built.passed, "{}", built.context);
    assert_eq!(sc.ran("build"), 1);

    let r = full_result(&sc);
    assert!(r.passed, "{}", r.context);
    assert_eq!(sc.ran("build"), 1, "the build ran again");
    assert_eq!((sc.ran("lint"), sc.ran("test")), (1, 1));
    assert_eq!(r.tested_sha, head);
    let build = r
        .stages
        .iter()
        .find(|s| s.stage == Stage::Build)
        .expect("a build stage");
    assert_eq!(build.status, "pass");
    assert_eq!(build.passed_on.as_deref(), Some(head.as_str()));
    assert_eq!(build.note.as_deref(), Some(memo::skip_note(&head).as_str()));
    let check = r
        .checks
        .iter()
        .find(|c| c.name == "build")
        .expect("the build check");
    assert_eq!(check.status, "pass");
    assert!(
        check
            .summary
            .starts_with(&format!("passed at {}, files unchanged", &head[..12])),
        "{}",
        check.summary
    );
    assert_eq!(check.seconds, 0);
    // The other stages had no pass to stand on: they ran.
    for stage in [Stage::Lint, Stage::Test] {
        let s = r.stages.iter().find(|s| s.stage == stage).expect("a stage");
        assert_eq!((s.status.as_str(), s.passed_on.as_deref()), ("pass", None));
    }
}

#[test]
fn a_full_verify_builds_again_when_a_covered_file_appeared_after_the_build_stage() {
    // The suites between merged-build and verify (#4595) left a file the build covers: verify
    // builds again rather than stand on a pass that didn't see it.
    let sc = build_scratch();
    sc.run(Stage::Build);
    assert_eq!(sc.ran("build"), 1);
    sc.write("src/generated.c", "int g;\n");
    let r = full_result(&sc);
    assert!(r.passed, "{}", r.context);
    assert_eq!(sc.ran("build"), 2, "the untracked file is a change");
    let build = r
        .stages
        .iter()
        .find(|s| s.stage == Stage::Build)
        .expect("a build stage");
    assert_eq!(build.passed_on, None);
}

#[test]
fn a_different_plan_key_or_deciders_finds_no_pass() {
    let sc = Scratch::new();
    sc.run(Stage::Device);
    let st = Store::open(&sc.repo).unwrap();
    let rec = sc.record(Stage::Device);
    let Memo {
        deciders, plan_key, ..
    } = rec.memo.clone().unwrap();
    let cfg = crate::pipeline::verify_config::parse_verify_config(
        &sc.config_text(""),
        ".conductor/verify.toml",
    )
    .unwrap();
    assert!(memo::find_skip(&st, Stage::Device, &deciders, &plan_key, &cfg, &sc.repo).is_some());
    assert!(memo::find_skip(&st, Stage::Device, &deciders, "{}", &cfg, &sc.repo).is_none());
    assert!(memo::find_skip(&st, Stage::Device, "other", &plan_key, &cfg, &sc.repo).is_none());
    // A memo whose commit no longer exists runs the stage.
    let gone = Memo {
        passed_on: "0".repeat(40),
        deciders: deciders.clone(),
        plan_key: plan_key.clone(),
        covers_key: String::new(),
    };
    let d2 = tempfile::tempdir().unwrap();
    let st2 = Store::at(d2.path().to_path_buf());
    st2.write(
        &"1".repeat(40),
        Stage::Device,
        &rec.result,
        true,
        Some(&gone),
    )
    .unwrap();
    assert!(memo::find_skip(&st2, Stage::Device, &deciders, &plan_key, &cfg, &sc.repo).is_none());
}

fn stage_status(r: &VerifyResult) -> &str {
    r.stages.first().map_or("", |s| s.status.as_str())
}

#[test]
fn defer_leaves_a_changed_device_stage_for_the_end_of_the_review() {
    let sc = Scratch::new();
    // ios/a.swift changed and the stage never passed: deferred, nothing runs or is kept.
    let r = sc.defer();
    assert!(r.passed, "{}", r.context);
    assert_eq!(sc.ran("device"), 0);
    assert_eq!(stage_status(&r), "deferred");
    assert_eq!(r.markers, s(&["device_pending"]));
    assert_eq!(passed_on(&r), None);
    assert_eq!(
        r.stages[0].note.as_deref(),
        Some("deferred: left for the end of the review; not passed yet on this branch")
    );
    assert!(
        r.checks.iter().all(|c| c.status == "skipped"),
        "{:?}",
        r.checks
    );
    assert!(
        r.context.starts_with("PASS: verify-device deferred"),
        "{}",
        r.context
    );
    let st = Store::open(&sc.repo).unwrap();
    assert!(st.read(&sc.head(), Stage::Device).is_none(), "no record");
    let v = serde_json::to_value(&r).unwrap();
    assert_eq!(
        schema::check_result(&v, &source(), "verify-device", Some(Stage::Device)),
        Ok(())
    );

    // The approval-time run (no defer) runs it and remembers the pass.
    let a = sc.head();
    let r = sc.run(Stage::Device);
    assert!(r.passed);
    assert_eq!(sc.ran("device"), 1);

    // A review fix inside its paths: deferred again, naming the commit it last passed on.
    sc.write("ios/a.swift", "let a = 5\n");
    sc.commit("ios review fix");
    let r = sc.defer();
    assert_eq!(sc.ran("device"), 1, "deferred, not run");
    assert_eq!(stage_status(&r), "deferred");
    assert_eq!(passed_on(&r), Some(a.as_str()));
    assert_eq!(
        r.stages[0].note.as_deref(),
        Some(
            format!(
                "deferred: left for the end of the review; last passed at {}",
                &a[..12]
            )
            .as_str()
        )
    );
    assert!(st.read(&sc.head(), Stage::Device).is_none(), "no record");
    assert_eq!(memo::last_pass(&st, Stage::Device), Some(a.clone()));
    // A second deferral doesn't hide the change from the next real run.
    sc.defer();
    sc.run(Stage::Device);
    assert_eq!(sc.ran("device"), 2);
}

#[test]
fn defer_skips_as_before_when_review_fixes_touch_no_covered_file() {
    let sc = Scratch::new();
    let a = sc.head();
    sc.run(Stage::Device);
    sc.write("src/x.c", "int x = 1;\n");
    sc.commit("src review fix");
    let r = sc.defer();
    assert!(r.passed, "{}", r.context);
    assert_eq!(sc.ran("device"), 1);
    assert_eq!(stage_status(&r), "pass");
    assert!(r.markers.is_empty(), "{:?}", r.markers);
    assert_eq!(passed_on(&r), Some(a.as_str()));
    // A skip is kept as without --defer.
    assert_eq!(sc.record(Stage::Device).memo.unwrap().passed_on, a);
}

#[test]
fn defer_in_a_repo_without_device_checks_has_nothing_to_run() {
    let sc = Scratch::new();
    sc.write(
        ".conductor/verify.toml",
        &format!(
            "[commands]\nlint = [\"echo lint >> {log}\"]\ntest = [\"echo test >> {log}\"]\n",
            log = sc.log.display()
        ),
    );
    sc.commit("no device checks");
    let r = sc.defer();
    assert!(r.passed, "{}", r.context);
    assert_eq!(stage_status(&r), "pass");
    assert_eq!(r.stages[0].note.as_deref(), Some("nothing to run"));
    assert!(r.markers.is_empty(), "{:?}", r.markers);
}

#[test]
fn defer_with_an_unmatched_device_entry_runs_nothing_and_defers_nothing() {
    let sc = Scratch::new();
    // Back out the ios change: the branch changes only src/x.c, so ios/ is unmatched.
    sc.write("ios/a.swift", "let a = 1\n");
    sc.write("src/x.c", "int x = 3;\n");
    sc.commit("src only");
    let r = sc.defer();
    assert_eq!(stage_status(&r), "pass");
    assert!(r.markers.is_empty(), "{:?}", r.markers);
    assert_eq!(sc.ran("device"), 0);
}

// --- the early device check (#4470) -------------------------------------------------------

/// The scratch config with `run_early` on its device entry: it logs `device-early`, prints a
/// libtest failure line and fails while the fail flag exists.
fn early_scratch() -> Scratch {
    let sc = Scratch::new();
    let early = format!(
        "run_early = '''echo device-early >> {log}; if test -e {flag}; then echo 'test app::ui::login ... FAILED'; exit 1; fi'''\n",
        log = sc.log.display(),
        flag = sc.fail_flag.display()
    );
    sc.write(".conductor/verify.toml", &sc.config_text(&early));
    sc.commit("run_early");
    sc
}

#[test]
fn early_runs_run_early_in_place_of_run_and_keeps_nothing() {
    let sc = early_scratch();
    let r = sc.early();
    assert!(r.passed, "{}", r.context);
    assert_eq!((sc.ran("device-early"), sc.ran("device")), (1, 0));
    assert_eq!(stage_status(&r), "deferred");
    assert_eq!(r.markers, s(&["device_pending"]));
    let note = r.stages[0].note.as_deref().unwrap();
    assert!(
        note.starts_with("early: ran the early check `echo device-early"),
        "{note}"
    );
    assert!(note.ends_with("runs at approval"), "{note}");
    // Its own name, never the full check's.
    let names: Vec<&str> = r.checks.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names.len(), 1, "{names:?}");
    assert!(
        names[0].starts_with("test_when (early): echo device-early"),
        "{names:?}"
    );
    assert_eq!(r.checks[0].status, "pass");
    assert!(
        r.context.starts_with("PASS: verify-device early: "),
        "{}",
        r.context
    );
    let st = Store::open(&sc.repo).unwrap();
    assert!(st.read(&sc.head(), Stage::Device).is_none(), "no record");
    assert_eq!(memo::last_pass(&st, Stage::Device), None, "no memo");
    let v = serde_json::to_value(&r).unwrap();
    assert_eq!(
        schema::check_result(&v, &source(), "verify-device", Some(Stage::Device)),
        Ok(())
    );
}

#[test]
fn after_an_early_pass_the_same_commit_is_pending_and_after_a_full_pass_it_isnt() {
    let sc = early_scratch();
    sc.early();
    // device-pending's question on the same commit: still pending.
    let r = sc.defer();
    assert_eq!(stage_status(&r), "deferred");
    assert_eq!(r.markers, s(&["device_pending"]));
    assert_eq!(sc.ran("device"), 0);
    // The approval-time run (no early) runs `run` once and remembers it.
    let a = sc.head();
    let r = sc.run(Stage::Device);
    assert!(r.passed, "{}", r.context);
    assert_eq!(stage_status(&r), "pass");
    assert_eq!(sc.ran("device"), 1);
    assert_eq!(sc.record(Stage::Device).memo.unwrap().passed_on, a);
    // Now nothing is pending on that commit.
    let r = sc.defer();
    assert_eq!(stage_status(&r), "pass");
    assert!(r.markers.is_empty(), "{:?}", r.markers);
    assert_eq!(sc.ran("device"), 1);
    // And a later early run on it skips on the full pass, which wins over early.
    let r = sc.early();
    assert_eq!(stage_status(&r), "pass");
    assert_eq!(passed_on(&r), Some(a.as_str()));
    assert_eq!(sc.ran("device-early"), 1);
}

#[test]
fn an_early_pass_names_the_last_full_pass() {
    let sc = early_scratch();
    let a = sc.head();
    sc.run(Stage::Device);
    sc.write("ios/a.swift", "let a = 7\n");
    sc.commit("ios fix");
    let r = sc.early();
    assert_eq!(stage_status(&r), "deferred");
    assert_eq!(passed_on(&r), Some(a.as_str()));
    assert_eq!((sc.ran("device-early"), sc.ran("device")), (1, 1));
}

#[test]
fn a_failing_early_check_is_an_ordinary_failure_with_its_command_and_tests() {
    let sc = early_scratch();
    std::fs::write(&sc.fail_flag, "").unwrap();
    let r = sc.early();
    assert!(!r.passed, "{}", r.context);
    assert_eq!(stage_status(&r), "fail");
    assert!(
        r.markers.contains(&"has_failures".to_string()),
        "{:?}",
        r.markers
    );
    assert!(!r.markers.contains(&"device_pending".to_string()));
    assert!(
        r.context.contains("Command: echo device-early"),
        "{}",
        r.context
    );
    assert!(
        r.context.contains("Failing tests: app::ui::login"),
        "{}",
        r.context
    );
    assert!(
        r.failures
            .iter()
            .all(|f| f.starts_with("test_when (early): ")),
        "{:?}",
        r.failures
    );
    assert_eq!(sc.ran("device"), 0);
    let st = Store::open(&sc.repo).unwrap();
    assert!(st.read(&sc.head(), Stage::Device).is_none(), "no record");
    // The round after the fix runs the early check again.
    std::fs::remove_file(&sc.fail_flag).unwrap();
    sc.write("ios/a.swift", "let a = 8\n");
    sc.commit("fix");
    let r = sc.early();
    assert!(r.passed, "{}", r.context);
    assert_eq!((sc.ran("device-early"), sc.ran("device")), (2, 0));
    assert_eq!(stage_status(&r), "deferred");
}

#[test]
fn early_with_an_entry_without_run_early_runs_run_and_remembers_it() {
    let sc = Scratch::new();
    let a = sc.head();
    let r = sc.early();
    assert!(r.passed, "{}", r.context);
    assert_eq!(sc.ran("device"), 1);
    assert_eq!(stage_status(&r), "pass");
    assert!(r.markers.is_empty(), "{:?}", r.markers);
    assert_eq!(sc.record(Stage::Device).memo.unwrap().passed_on, a);
    // Nothing is pending afterwards.
    let r = sc.defer();
    assert_eq!(stage_status(&r), "pass");
    assert!(r.markers.is_empty(), "{:?}", r.markers);
}

#[test]
fn without_early_an_entry_with_run_early_runs_run() {
    let sc = early_scratch();
    let r = sc.run(Stage::Device);
    assert!(r.passed, "{}", r.context);
    assert_eq!((sc.ran("device-early"), sc.ran("device")), (0, 1));
    assert_eq!(stage_status(&r), "pass");
    assert!(r.checks[0].name.starts_with("test_when: echo device"));
}

#[test]
fn the_merge_keeps_a_deferred_stage_as_a_pass() {
    let sha = "abc123";
    let note = memo::defer_note(Some("0123456789abcdef"));
    let got: Vec<(Stage, Option<Got>)> = DEFAULT_ORDER
        .iter()
        .map(|st| {
            let mut r = Recorder::default();
            let mut status = status(*st, "pass", 0);
            if *st == Stage::Device {
                r.skip("device: ./sim.sh", &note);
                status.status = "deferred".to_string();
                status.note = Some(note.clone());
                status.passed_on = Some("0123456789abcdef".to_string());
            } else {
                r.pass(&format!("{st} check"), "ok", 0);
            }
            let res = r.result(None, &common(sha), st.as_str(), vec![status]);
            (
                *st,
                Some(Got {
                    result: res,
                    clean: true,
                }),
            )
        })
        .collect();
    let merged = store::merge(&DEFAULT_ORDER, sha, got, &out());
    assert!(merged.passed, "{}", merged.context);
    let device = merged
        .stages
        .iter()
        .find(|s| s.stage == Stage::Device)
        .unwrap();
    assert_eq!(device.status, "deferred");
    assert_eq!(device.passed_on.as_deref(), Some("0123456789abcdef"));
    assert_eq!(device.note.as_deref(), Some(note.as_str()));
    assert!(
        merged
            .context
            .ends_with(&format!("\nDEFERRED: verify-device {note}.")),
        "{}",
        merged.context
    );
    let v = serde_json::to_value(&merged).unwrap();
    assert_eq!(schema::check_result(&v, &source(), "verify", None), Ok(()));
}

#[test]
fn run_jobs_follow_the_compute_size_the_caller_passes() {
    // 12 cores over 3 places: 4 jobs, no note.
    assert_eq!(
        jobs_for(None, 12, &ComputePlaces::of(3)),
        ("4".to_string(), None)
    );
    // A held pool has 0 places, which count as 1: all the cores.
    assert_eq!(
        jobs_for(None, 12, &ComputePlaces::of(0)),
        ("12".to_string(), None)
    );
    // The caller's note goes with the size it gave.
    let noted = ComputePlaces {
        size: Some(4),
        note: Some("from elsewhere".to_string()),
    };
    assert_eq!(
        jobs_for(None, 12, &noted),
        ("3".to_string(), Some("from elsewhere".to_string()))
    );
    // Not given: the default size is assumed, and the result line says so.
    let (jobs, note) = jobs_for(None, 12, &ComputePlaces::default());
    assert_eq!(jobs, "6");
    assert!(note.unwrap().contains("not given"));
    // A RUN_JOBS already set is kept, with no note.
    for places in [ComputePlaces::default(), noted] {
        assert_eq!(jobs_for(Some("5"), 12, &places), ("5".to_string(), None));
    }
}

// --- progress (#4329) -----------------------------------------------------------------------

/// Run the test stage of a scratch repo whose `[commands] test` is `cmds` (TOML literal strings),
/// printing every change at once: the result and the progress lines.
fn run_with_progress(cmds: &[&str]) -> (VerifyResult, Vec<String>) {
    let sc = Scratch::new();
    let list: Vec<String> = cmds.iter().map(|c| format!("'''{c}'''")).collect();
    sc.write(
        ".conductor/verify.toml",
        &format!("[commands]\ntest = [{}]\n", list.join(", ")),
    );
    sc.write("src/x.c", "int x = 1;\n");
    sc.commit("commands");
    let lines = SharedSink::default();
    let mut progress = Reporter::new(Box::new(lines.clone()));
    progress.min_gap = Duration::ZERO;
    let opts = VerifyOptions {
        repo: sc.repo.clone(),
        config: sc.repo.join(".conductor/verify.toml"),
        config_display: ".conductor/verify.toml".to_string(),
        base: "main".to_string(),
        stage: Some(Stage::Test),
        summary: false,
        defer: false,
        early: false,
        device_on_base: false,
        before_pr: false,
        compute_places: ComputePlaces::of(2),
        passed_suites: None,
        run_id: None,
    };
    let result = match run_verify_with(&HOST, &opts, progress) {
        VerifyOutcome::Result(r) => *r,
        other => panic!("verify ended {other:?}"),
    };
    let text = lines.take();
    (result, text.lines().map(str::to_string).collect())
}

#[test]
fn each_check_starts_with_a_progress_line_in_order() {
    let (r, lines) = run_with_progress(&["true", "echo hello"]);
    assert!(r.passed, "{}", r.context);
    assert_eq!(
        lines,
        [
            r#"<<<PROGRESS>>> {"doing":"test: true"}"#,
            r#"<<<PROGRESS>>> {"doing":"test: echo hello"}"#,
        ]
    );
}

#[test]
fn a_commands_own_progress_line_is_passed_on_unchanged_until_it_ends() {
    let own = r#"<<<PROGRESS>>>  {"total": 74, "doing": "UI tests", "done": 43}"#;
    let (r, lines) = run_with_progress(&[&format!("echo '{own}'; true"), "true"]);
    assert!(r.passed, "{}", r.context);
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert_eq!(lines[1], own);
    assert_eq!(lines[2], r#"<<<PROGRESS>>> {"doing":"test: true"}"#);
}

#[test]
fn an_invalid_progress_line_stays_ordinary_output() {
    let bad = r#"<<<PROGRESS>>> {"done": 1}"#;
    // Printed in two parts, so the failure's "Command:" line doesn't hold the line itself.
    let (r, lines) =
        run_with_progress(&[r#"printf '%s %s\n' '<<<PROGRESS>>>' '{"done": 1}'; exit 1"#]);
    assert!(!r.passed);
    assert!(r.context.contains(bad), "{}", r.context);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(!lines.contains(&bad.to_string()), "{lines:?}");
}

#[test]
fn the_spool_keeps_a_commands_progress_lines() {
    let d = tempfile::tempdir().unwrap();
    let log = d.path().join("out.log");
    let cmd = r#"echo one; echo '<<<PROGRESS>>> {"doing":"x"}' >&2; printf two"#;
    let lines = SharedSink::default();
    let mut progress = Reporter::new(Box::new(lines.clone()));
    progress.min_gap = Duration::ZERO;
    progress.start("check", Instant::now());
    let spec = Spec::bash(cmd, d.path(), exec::clean_env(), log.clone());
    assert!(exec::run_watched(&spec, &mut progress).unwrap().success());
    let own = "<<<PROGRESS>>> {\"doing\":\"x\"}\n";
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        format!("one\n{own}two")
    );
    let printed = lines.take();
    assert_eq!(
        printed,
        format!("<<<PROGRESS>>> {{\"doing\":\"check\"}}\n{own}")
    );
}

// --- the commands' events (#4760) ----------------------------------------------------------

/// A bash function for the commands below, put before the rest of one: `ev FIELDS` appends a
/// `jsonl-1` event with the kind and fields `FIELDS`, stamped now, to the command's events file.
const EV: &str = r#"ev() { printf '{"at":"%s",%s}\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$1" >> "$RUNKON_EVENTS_FILE"; }; "#;

/// A test stage whose `[commands] test` is `cmds` (TOML literal strings), run with the
/// reporter `progress`: the scratch repo, whose parent holds the files the commands leave, and
/// the outcome.
fn verify_cmds(cmds: &[String], progress: Reporter) -> (Scratch, VerifyOutcome) {
    verify_toml(&test_cmds(cmds), progress)
}

/// The verify.toml whose `[commands] test` is `cmds` (TOML literal strings).
fn test_cmds(cmds: &[String]) -> String {
    let list: Vec<String> = cmds.iter().map(|c| format!("'''{c}'''")).collect();
    format!("[commands]\ntest = [{}]\n", list.join(", "))
}

/// [`verify_cmds`] with the verify.toml `toml`: a test stage of a change to `src/x.c`.
fn verify_toml(toml: &str, progress: Reporter) -> (Scratch, VerifyOutcome) {
    let sc = Scratch::new();
    sc.write(".conductor/verify.toml", toml);
    sc.write("src/x.c", "int x = 1;\n");
    sc.commit("commands");
    let opts = VerifyOptions {
        repo: sc.repo.clone(),
        config: sc.repo.join(".conductor/verify.toml"),
        config_display: ".conductor/verify.toml".to_string(),
        base: "main".to_string(),
        stage: Some(Stage::Test),
        summary: false,
        defer: false,
        early: false,
        device_on_base: false,
        before_pr: false,
        compute_places: ComputePlaces::of(2),
        passed_suites: None,
        run_id: None,
    };
    let outcome = run_verify_with(&HOST, &opts, progress);
    (sc, outcome)
}

/// What a run of [`run_with_events`] printed and warned.
struct EventsRun {
    sc: Scratch,
    outcome: VerifyOutcome,
    /// The progress lines.
    lines: Vec<String>,
    /// The copy of the commands' output, with verify's warnings.
    copy: String,
}

impl EventsRun {
    fn result(&self) -> &VerifyResult {
        match &self.outcome {
            VerifyOutcome::Result(r) => r,
            other => panic!("verify ended {other:?}"),
        }
    }

    /// A file the commands leave next to the scratch repo.
    fn left(&self, name: &str) -> PathBuf {
        self.sc.repo.parent().unwrap().join(name)
    }

    /// The copy up to the warnings printed again at the end.
    fn copy_once(&self) -> &str {
        self.copy.split(WARNINGS_AGAIN).next().unwrap_or_default()
    }

    /// Verify's warnings about the commands' events.
    fn event_warnings(&self) -> Vec<&str> {
        self.copy_once()
            .lines()
            .filter(|l| l.starts_with("WARNING: ") && (l.contains("event") || l.contains("wait")))
            .collect()
    }
}

/// [`verify_cmds`] with a reporter that prints every change and copies the output, passing the
/// events on to the step's file `step`, or without a step file when `step` is `None`.
fn run_with_events(cmds: &[String], step: Option<&Path>) -> EventsRun {
    let (mut progress, lines, copy) = echoing();
    if let Some(step) = step {
        progress = progress.with_relay(runkon_events::Channel::new(step, runkon_events::JSONL_1));
    }
    let (sc, outcome) = verify_cmds(cmds, progress);
    let lines = lines.take().lines().map(str::to_string).collect();
    EventsRun {
        sc,
        outcome,
        lines,
        copy: copy.take(),
    }
}

/// The events in the step's file `step`, without their times; none when it isn't there.
fn step_events(step: &Path) -> Vec<runkon_events::ScriptEvent> {
    use runkon_events::EventReader;
    let bytes = std::fs::read(step).unwrap_or_default();
    let read = runkon_events::JsonlReader::new().read(&bytes);
    assert!(read.rejected.is_empty(), "{:?}", read.rejected);
    read.events.into_iter().map(|e| e.event).collect()
}

/// The exit code `conductor pipeline verify` gives `outcome`, as its handler in conductor-cli.
fn exit_code(outcome: &VerifyOutcome) -> i32 {
    match outcome {
        VerifyOutcome::Result(_) => 0,
        VerifyOutcome::Cancelled => 143,
        VerifyOutcome::DiskFull { .. } => 75,
        VerifyOutcome::Misfit(_) => 1,
    }
}

fn wait_person(message: &str) -> runkon_events::ScriptEvent {
    runkon_events::ScriptEvent::WaitPerson {
        message: message.to_string(),
    }
}

#[test]
fn a_progress_event_is_the_commands_progress_until_it_ends() {
    let d = tempfile::tempdir().unwrap();
    let step = d.path().join("step.jsonl");
    let first =
        format!(r#"{EV}ev '"kind":"progress","doing":"UI tests","done":1,"total":3'; sleep 0.5"#);
    let run = run_with_events(&[first, "true".to_string()], Some(&step));
    assert!(run.result().passed, "{}", run.result().context);
    assert_eq!(run.lines.len(), 3, "{:?}", run.lines);
    assert!(
        run.lines[0].starts_with(r#"<<<PROGRESS>>> {"doing":"test: ev() {"#),
        "{:?}",
        run.lines
    );
    // While the command runs, verify's own line doesn't come back: the event stands.
    assert_eq!(
        run.lines[1],
        r#"<<<PROGRESS>>> {"doing":"UI tests","done":1,"total":3}"#
    );
    // The next command gets verify's line.
    assert_eq!(run.lines[2], r#"<<<PROGRESS>>> {"doing":"test: true"}"#);
    // Progress isn't a wait: nothing went to the step's file.
    assert_eq!(step_events(&step), []);
}

#[test]
fn the_waits_reach_the_steps_file_in_order_with_their_text() {
    let d = tempfile::tempdir().unwrap();
    let step = d.path().join("step.jsonl");
    let cmd = format!(
        "{EV}{}{}{}",
        r#"ev '"kind":"wait_person","message":"Allow access in the dialog"'; "#,
        r#"ev '"kind":"wait_quiet","message":"CI checks","until":"2027-01-01T00:20:00Z"'; "#,
        r#"ev '"kind":"wait_clear"'"#,
    );
    let run = run_with_events(&[cmd], Some(&step));
    assert!(run.result().passed, "{}", run.result().context);
    // In order, with their text, and no clear of verify's after the command's own.
    assert_eq!(
        step_events(&step),
        [
            wait_person("Allow access in the dialog"),
            runkon_events::ScriptEvent::WaitQuiet {
                message: "CI checks".to_string(),
                until: Some("2027-01-01T00:20:00Z".parse().unwrap()),
            },
            runkon_events::ScriptEvent::WaitClear,
        ]
    );
    assert_eq!(run.event_warnings(), Vec::<&str>::new(), "{}", run.copy);
}

#[test]
fn a_wait_left_open_is_cleared_when_the_command_succeeds_or_fails() {
    for (exit, passed) in [(0, true), (1, false)] {
        let d = tempfile::tempdir().unwrap();
        let step = d.path().join("step.jsonl");
        let cmd = format!(r#"{EV}ev '"kind":"wait_person","message":"Unlock"'; exit {exit}"#);
        let run = run_with_events(&[cmd, "true".to_string()], Some(&step));
        assert_eq!(run.result().passed, passed, "{}", run.result().context);
        assert_eq!(
            step_events(&step),
            [wait_person("Unlock"), runkon_events::ScriptEvent::WaitClear],
            "exit {exit}"
        );
    }
}

#[test]
fn a_wait_left_open_is_cleared_when_the_command_times_out() {
    let d = tempfile::tempdir().unwrap();
    let step = d.path().join("step.jsonl");
    let lines = SharedSink::default();
    let mut progress = Reporter::new(Box::new(lines.clone()))
        .with_relay(runkon_events::Channel::new(&step, runkon_events::JSONL_1));
    progress.start("check", Instant::now());
    let cmd = format!(r#"{EV}ev '"kind":"wait_person","message":"Unlock"'; sleep 30"#);
    let spec =
        Spec::bash(&cmd, d.path(), exec::clean_env(), d.path().join("1.log")).with_timeout(Some(1));
    let ended = exec::run_watched(&spec, &mut progress).unwrap();
    assert_eq!(ended, Ended::TimedOut { secs: 1 });
    assert_eq!(
        step_events(&step),
        [wait_person("Unlock"), runkon_events::ScriptEvent::WaitClear]
    );
}

#[test]
fn each_command_has_its_own_file_and_a_late_event_of_the_first_isnt_the_seconds() {
    let d = tempfile::tempdir().unwrap();
    let step = d.path().join("step.jsonl");
    // The first leaves a process that reports once the second has started.
    let first = format!(
        "{EV}{}{}{}",
        r#"echo "$RUNKON_EVENTS_FILE" > ../first; "#,
        r#"( while [ ! -e ../second ]; do sleep 0.05; done; ev '"kind":"progress","doing":"late"'; "#,
        r#"ev '"kind":"wait_person","message":"late"'; touch ../late ) >/dev/null 2>&1 &"#,
    );
    let second = concat!(
        r#"echo "$RUNKON_EVENTS_FILE" > ../second; "#,
        r#"for _ in $(seq 200); do [ -e ../late ] && break; sleep 0.05; done; "#,
        r#"[ -e ../late ] && sleep 0.3"#,
    );
    let run = run_with_events(&[first, second.to_string()], Some(&step));
    assert!(run.result().passed, "{}", run.result().context);
    let first = std::fs::read_to_string(run.left("first")).unwrap();
    let second = std::fs::read_to_string(run.left("second")).unwrap();
    assert!(!first.trim().is_empty() && !second.trim().is_empty());
    assert_ne!(first, second);
    assert!(
        !run.lines.iter().any(|l| l.contains("late")),
        "{:?}",
        run.lines
    );
    assert_eq!(step_events(&step), []);
}

#[test]
fn without_a_step_file_the_commands_get_none_and_the_result_is_as_before() {
    // The step's own variables never reach a command, whoever set them; the event command does.
    for k in [
        runkon_events::EVENTS_FILE_VAR,
        runkon_events::EVENTS_FORMAT_VAR,
    ] {
        assert!(!exec::keeps_env(k), "{k} kept");
    }
    assert!(exec::keeps_env(runkon_events::EVENT_COMMAND_VAR));
    let d = tempfile::tempdir().unwrap();
    let env: Vec<(std::ffi::OsString, std::ffi::OsString)> = exec::clean_env()
        .into_iter()
        .chain([
            (
                runkon_events::EVENTS_FILE_VAR.into(),
                d.path().join("step.jsonl").into(),
            ),
            (runkon_events::EVENTS_FORMAT_VAR.into(), "jsonl-1".into()),
        ])
        .filter(|(k, _)| exec::keeps_env(&k.to_string_lossy()))
        .collect();
    let log = d.path().join("1.log");
    let spec = Spec::bash(
        r#"echo "${RUNKON_EVENTS_FILE-unset} ${RUNKON_EVENTS_FORMAT-unset}""#,
        d.path(),
        env,
        log.clone(),
    );
    assert!(exec::run_watched(&spec, &mut Reporter::silent())
        .unwrap()
        .success());
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "unset unset\n");
    assert!(!d.path().join("1.log.events").exists());

    // Through verify without a step file: the commands see neither variable, and no warning.
    let unset =
        r#"test "${RUNKON_EVENTS_FILE-unset} ${RUNKON_EVENTS_FORMAT-unset}" = "unset unset""#;
    let run = run_with_events(&[unset.to_string()], None);
    assert!(run.result().passed, "{}", run.result().context);
    assert_eq!(run.lines.len(), 1, "{:?}", run.lines);
    assert_eq!(run.event_warnings(), Vec::<&str>::new(), "{}", run.copy);

    // A command that reports nothing: the same lines and result with a step file and without.
    let cmds = ["echo hello".to_string(), "echo bye; exit 1".to_string()];
    let step = d.path().join("step.jsonl");
    let with = run_with_events(&cmds, Some(&step));
    let without = run_with_events(&cmds, None);
    assert_eq!(with.lines, without.lines);
    let (w, wo) = (with.result(), without.result());
    assert!(!wo.passed);
    assert_eq!(
        (&w.markers, w.passed, w.failure_count, &w.failures),
        (&wo.markers, wo.passed, wo.failure_count, &wo.failures)
    );
    assert_eq!(step_events(&step), []);
}

#[test]
fn a_malformed_event_is_a_warning_and_changes_no_result() {
    let d = tempfile::tempdir().unwrap();
    for exit in [0, 1] {
        // The same command, with a step file (its bad event is read) and without (none is).
        let cmd = format!(
            r#"if [ -n "${{RUNKON_EVENTS_FILE-}}" ]; then echo 'not json' >> "$RUNKON_EVENTS_FILE"; fi; exit {exit}"#
        );
        let step = d.path().join(format!("step-{exit}.jsonl"));
        let with = run_with_events(std::slice::from_ref(&cmd), Some(&step));
        let without = run_with_events(&[cmd], None);
        let warned = with.event_warnings();
        assert_eq!(warned.len(), 1, "{}", with.copy);
        assert!(
            warned[0].starts_with("WARNING: verify: test: ")
                && warned[0].contains("an event of the command could not be read"),
            "{}",
            with.copy
        );
        assert_eq!(
            without.event_warnings(),
            Vec::<&str>::new(),
            "{}",
            without.copy
        );
        let (w, wo) = (with.result(), without.result());
        assert_eq!(w.markers, wo.markers, "exit {exit}");
        assert_eq!(w.passed, wo.passed, "exit {exit}");
        assert_eq!(w.passed, exit == 0);
        assert_eq!(w.failure_count, wo.failure_count, "exit {exit}");
        assert_eq!(exit_code(&with.outcome), exit_code(&without.outcome));
        assert_eq!(step_events(&step), []);
    }
}

#[test]
fn a_step_file_that_cant_be_written_is_one_warning_and_changes_no_result() {
    let d = tempfile::tempdir().unwrap();
    let step = d.path().join("missing/step.jsonl");
    let cmd =
        format!(r#"{EV}ev '"kind":"wait_person","message":"a"'; ev '"kind":"wait_clear"'; exit 1"#);
    let with = run_with_events(std::slice::from_ref(&cmd), Some(&step));
    let without = run_with_events(&[cmd], None);
    let warned = with.event_warnings();
    assert_eq!(warned.len(), 1, "{}", with.copy);
    assert!(
        warned[0].contains("a wait could not be passed on to the step"),
        "{}",
        with.copy
    );
    let (w, wo) = (with.result(), without.result());
    assert_eq!(
        (&w.markers, w.passed, w.failure_count),
        (&wo.markers, wo.passed, wo.failure_count)
    );
    assert_eq!(exit_code(&with.outcome), exit_code(&without.outcome));
    assert!(!step.exists());
}

#[test]
fn an_events_file_that_cant_be_made_is_a_warning_and_the_command_runs_without_one() {
    let d = tempfile::tempdir().unwrap();
    let step = d.path().join("step.jsonl");
    let (lines, copy) = (SharedSink::default(), SharedSink::default());
    let mut progress = Reporter::with_echo(Box::new(lines.clone()), Box::new(copy.clone()))
        .with_relay(runkon_events::Channel::new(&step, runkon_events::JSONL_1));
    progress.start("check", Instant::now());
    // A directory is in the way of the log's events file.
    let log = d.path().join("1.log");
    std::fs::create_dir(d.path().join("1.log.events")).unwrap();
    let spec = Spec::bash(
        r#"echo "${RUNKON_EVENTS_FILE-unset}""#,
        d.path(),
        exec::clean_env(),
        log.clone(),
    );
    assert!(exec::run_watched(&spec, &mut progress).unwrap().success());
    progress.finish();
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "unset\n");
    let copied = copy.take();
    assert!(
        copied.contains("WARNING: verify: check: the command's events file")
            && copied.contains("the command runs without events"),
        "{copied}"
    );
}

// --- quiet commands (#4619) ------------------------------------------------------------------

/// The text of the quiet-command warning, after the command and its time.
const NEVER_SAID: &str = "never said what it was doing";

/// verify with the verify.toml `toml` in a script step: a step file, and the reporter judging
/// quiet commands from no time on when `judge` (what `RUNKON_EVENT` turns on), else not.
fn run_quiet(toml: &str, judge: bool) -> EventsRun {
    let d = tempfile::tempdir().unwrap();
    let (mut progress, lines, copy) = echoing();
    progress = progress.with_relay(runkon_events::Channel::new(
        d.path().join("step.jsonl"),
        runkon_events::JSONL_1,
    ));
    if judge {
        progress = progress.with_quiet_after(Duration::ZERO);
    }
    let (sc, outcome) = verify_toml(toml, progress);
    let lines = lines.take().lines().map(str::to_string).collect();
    EventsRun {
        sc,
        outcome,
        lines,
        copy: copy.take(),
    }
}

impl EventsRun {
    /// Verify's warnings about quiet commands, where it printed them first.
    fn quiet_warnings(&self) -> Vec<&str> {
        self.copy_once()
            .lines()
            .filter(|l| l.starts_with("WARNING: ") && l.contains(NEVER_SAID))
            .collect()
    }
}

#[test]
fn a_command_without_progress_is_warned_about_once_by_name() {
    let run = run_quiet(&test_cmds(&["echo hi".to_string()]), true);
    assert!(run.result().passed, "{}", run.result().context);
    assert_eq!(
        run.quiet_warnings(),
        ["WARNING: echo hi ran 0s and never said what it was doing: see \"Progress\" in pipeline/README.md"],
        "{}",
        run.copy
    );
    // Again at the end of the log, with verify's other warnings.
    let again = run.copy.split(WARNINGS_AGAIN).nth(1).unwrap_or_default();
    assert!(again.contains(NEVER_SAID), "{}", run.copy);
}

#[test]
fn a_valid_own_line_nextests_counter_or_a_progress_event_is_progress_and_a_wait_isnt() {
    let own = r#"echo '<<<PROGRESS>>> {"doing":"UI tests","done":1,"total":3}'"#;
    let counter = "echo '        PASS [   0.010s] (   1/3) krate tests::t1'";
    let event = format!(r#"{EV}ev '"kind":"progress","doing":"UI tests"'"#);
    let invalid = r#"echo '<<<PROGRESS>>> {"done":1}'"#;
    let wait = format!(r#"{EV}ev '"kind":"wait_person","message":"a"'; ev '"kind":"wait_clear"'"#);
    let cases = [
        (own.to_string(), None),
        (counter.to_string(), None),
        (event, None),
        (
            invalid.to_string(),
            Some("(it printed a progress line that isn't valid)"),
        ),
        (wait, Some("never said what it was doing: see")),
    ];
    for (cmd, warned) in cases {
        let run = run_quiet(&test_cmds(std::slice::from_ref(&cmd)), true);
        assert!(run.result().passed, "{cmd}: {}", run.result().context);
        let warnings = run.quiet_warnings();
        match warned {
            None => assert_eq!(warnings, Vec::<&str>::new(), "{cmd}"),
            Some(text) => {
                assert_eq!(warnings.len(), 1, "{cmd}: {}", run.copy);
                assert!(warnings[0].contains(text), "{cmd}: {}", run.copy);
            }
        }
    }
}

#[test]
fn the_warning_changes_no_result() {
    let toml = test_cmds(&["echo hello".to_string(), "echo bye; exit 1".to_string()]);
    let with = run_quiet(&toml, true);
    let without = run_quiet(&toml, false);
    assert_eq!(with.quiet_warnings().len(), 1, "{}", with.copy);
    assert!(
        with.quiet_warnings()[0].contains("echo hello ran"),
        "{}",
        with.copy
    );
    assert_eq!(
        without.quiet_warnings(),
        Vec::<&str>::new(),
        "{}",
        without.copy
    );
    let (w, wo) = (with.result(), without.result());
    assert!(!wo.passed);
    assert_eq!(
        (&w.markers, w.passed, w.failure_count, &w.failures),
        (&wo.markers, wo.passed, wo.failure_count, &wo.failures)
    );
    assert_eq!(exit_code(&with.outcome), exit_code(&without.outcome));
}

#[test]
fn a_failed_or_timed_out_command_gives_no_warning() {
    for toml in [
        test_cmds(&["exit 1".to_string()]),
        "[commands]\ntest = [{ run = \"sleep 30\", timeout = 1 }]\n".to_string(),
    ] {
        let run = run_quiet(&toml, true);
        assert!(!run.result().passed, "{toml}: {}", run.result().context);
        assert_eq!(
            run.quiet_warnings(),
            Vec::<&str>::new(),
            "{toml}: {}",
            run.copy
        );
    }
}

#[test]
fn a_suite_with_repeat_3_gives_one_warning() {
    let toml = format!(
        "{}\n[[test_when]]\npaths = [\"src/\"]\nrun = \"echo once >> ../runs\"\nrepeat = 3\n",
        test_cmds(&["true".to_string()])
    );
    let run = run_quiet(&toml, true);
    assert!(run.result().passed, "{}", run.result().context);
    assert_eq!(
        std::fs::read_to_string(run.left("runs")).unwrap(),
        "once\nonce\nonce\n"
    );
    let suite: Vec<&str> = run
        .quiet_warnings()
        .into_iter()
        .filter(|w| w.contains("echo once >> ../runs ran"))
        .collect();
    assert_eq!(suite.len(), 1, "{}", run.copy);
}

#[test]
fn without_runkon_event_no_command_is_warned_about() {
    // What `watch_quiet_from_env` gives without `RUNKON_EVENT` (see `quiet_after_in`): a
    // reporter that doesn't judge, though the step's file is there.
    let toml = format!(
        "{}\n[[test_when]]\npaths = [\"src/\"]\nrun = \"true\"\n",
        test_cmds(&["true".to_string()])
    );
    let run = run_quiet(&toml, false);
    assert!(run.result().passed, "{}", run.result().context);
    assert_eq!(run.quiet_warnings(), Vec::<&str>::new(), "{}", run.copy);
}

// --- suites an earlier step of the run passed (#4410) ----------------------------------------

const UI: &str = "test_when: echo ui >> ../checks.log";
const OTHER: &str = "test_when: echo other >> ../checks.log";
const UNMATCHED: &str = "test_when: echo unmatched >> ../checks.log";
const UI_DEVICE: &str = "test_when: echo ui-device >> ../checks.log";

/// A [`Scratch`] whose verify.toml also has two test-stage suites and one device suite that
/// the change matches (`ios/`) and one it doesn't (`web/`); each appends its own word to the log.
/// The config goes on `main`, merged into `feat`, so the change is still only `ios/a.swift`.
fn passed_scratch() -> Scratch {
    let sc = Scratch::new();
    sc.git(&["checkout", "-q", "main"]);
    sc.write(
        ".conductor/verify.toml",
        &sc.config_text(
            r#"
[[test_when]]
paths = ["ios/"]
run = "echo ui >> ../checks.log"

[[test_when]]
paths = ["ios/"]
run = "echo other >> ../checks.log"

[[test_when]]
paths = ["web/"]
run = "echo unmatched >> ../checks.log"

[[test_when]]
paths = ["ios/"]
run = "echo ui-device >> ../checks.log"
stage = "device"
"#,
        ),
    );
    sc.commit("suites");
    sc.git(&["checkout", "-q", "feat"]);
    sc.git(&["merge", "-q", "--no-edit", "main"]);
    sc
}

fn passed_record(run: &str, head: &str, suites: &[&str]) -> String {
    json!({"run": run, "step": "merged-base-suites", "head": head, "suites": suites}).to_string()
}

fn run_passed(sc: &Scratch, stage: Stage, record: &str, run_id: Option<&str>) -> VerifyResult {
    let opts = VerifyOptions {
        repo: sc.repo.clone(),
        config: sc.repo.join(".conductor/verify.toml"),
        config_display: ".conductor/verify.toml".to_string(),
        base: "main".to_string(),
        stage: Some(stage),
        summary: false,
        defer: false,
        early: false,
        device_on_base: false,
        before_pr: false,
        compute_places: ComputePlaces::of(2),
        passed_suites: Some(record.to_string()),
        run_id: run_id.map(str::to_string),
    };
    match run_verify_with(&HOST, &opts, Reporter::silent()) {
        VerifyOutcome::Result(r) => *r,
        other => panic!("verify ended {other:?}"),
    }
}

fn check<'a>(r: &'a VerifyResult, name: &str) -> &'a result::CheckRecord {
    r.checks
        .iter()
        .find(|c| c.name == name)
        .unwrap_or_else(|| panic!("no check {name} in {:?}", r.checks))
}

#[test]
fn a_suite_passed_in_the_same_run_on_this_clean_head_is_reported_without_running() {
    let sc = passed_scratch();
    let head = sc.head();
    let r = run_passed(
        &sc,
        Stage::Test,
        &passed_record("run-1", &head, &[UI]),
        Some("run-1"),
    );
    assert!(r.passed, "{}", r.context);
    assert_eq!(sc.ran("ui"), 0, "not run again");
    let ui = check(&r, UI);
    assert_eq!(ui.status, "pass");
    assert_eq!(
        ui.summary,
        format!("passed in merged-base-suites on {}", &head[..7])
    );
    assert_eq!(ui.seconds, 0);
    // Everything else runs as before: the test command, an unlisted matched suite, and an
    // unmatched suite is skipped as usual.
    assert_eq!(sc.ran("test"), 1);
    assert_eq!(sc.ran("other"), 1);
    assert_eq!(check(&r, OTHER).summary, "ok");
    assert_eq!(sc.ran("unmatched"), 0);
    assert_eq!(check(&r, UNMATCHED).status, "skipped");
    assert_eq!(
        check(&r, UNMATCHED).summary,
        "skipped: no change under web/"
    );
}

#[test]
fn a_listed_unmatched_suite_stays_skipped() {
    let sc = passed_scratch();
    let head = sc.head();
    let r = run_passed(
        &sc,
        Stage::Test,
        &passed_record("run-1", &head, &[UNMATCHED]),
        Some("run-1"),
    );
    assert_eq!(check(&r, UNMATCHED).status, "skipped");
    assert_eq!(sc.ran("ui"), 1);
}

#[test]
fn another_head_a_dirty_tree_or_another_run_runs_the_suite() {
    // Another head: the commit before the suites' config.
    let sc = passed_scratch();
    let before = sc.git(&["rev-parse", "HEAD~1"]);
    let r = run_passed(
        &sc,
        Stage::Test,
        &passed_record("run-1", &before, &[UI]),
        Some("run-1"),
    );
    assert_eq!(sc.ran("ui"), 1, "another head");
    assert_eq!(check(&r, UI).summary, "ok");

    // A tracked file changed since the commit.
    let sc = passed_scratch();
    let head = sc.head();
    sc.write("README.md", "# changed\n");
    let r = run_passed(
        &sc,
        Stage::Test,
        &passed_record("run-1", &head, &[UI]),
        Some("run-1"),
    );
    assert_eq!(sc.ran("ui"), 1, "a dirty tree");
    assert_eq!(check(&r, UI).summary, "ok");

    // Another run, or none (a hand run).
    for own in [Some("run-2"), None] {
        let sc = passed_scratch();
        let head = sc.head();
        let r = run_passed(&sc, Stage::Test, &passed_record("run-1", &head, &[UI]), own);
        assert_eq!(sc.ran("ui"), 1, "run {own:?}");
        assert_eq!(check(&r, UI).summary, "ok");
    }

    // An unreadable or unfilled record.
    for raw in ["not json", "{{suites_passed_record}}", ""] {
        let sc = passed_scratch();
        let r = run_passed(&sc, Stage::Test, raw, Some("run-1"));
        assert_eq!(sc.ran("ui"), 1, "record {raw:?}");
        assert_eq!(check(&r, UI).summary, "ok");
    }
}

#[test]
fn a_device_suite_passed_in_the_same_run_is_reported_without_running() {
    let sc = passed_scratch();
    let head = sc.head();
    let r = run_passed(
        &sc,
        Stage::Device,
        &passed_record("run-1", &head, &[UI_DEVICE]),
        Some("run-1"),
    );
    assert!(r.passed, "{}", r.context);
    assert_eq!(sc.ran("ui-device"), 0);
    assert_eq!(
        check(&r, UI_DEVICE).summary,
        format!("passed in merged-base-suites on {}", &head[..7])
    );
    // The scratch's own device suite isn't listed and runs.
    assert_eq!(sc.ran("device"), 1);
}

// --- a check that fails on a full disk (#4449) -----------------------------------------------

/// A [`Scratch`] whose lint command runs `lint`, and whose test command logs that it ran.
fn disk_scratch(lint: &str) -> Scratch {
    let sc = Scratch::new();
    let test = format!("echo test >> {}", sc.log.display());
    sc.write(
        ".conductor/verify.toml",
        &format!(
            "conductor = \"true\"\n[commands]\nlint = [{}]\ntest = [{}]\n",
            json!(lint),
            json!(test)
        ),
    );
    sc.commit("disk config");
    sc
}

fn verify_all(sc: &Scratch) -> VerifyOutcome {
    let opts = VerifyOptions {
        repo: sc.repo.clone(),
        config: sc.repo.join(".conductor/verify.toml"),
        config_display: ".conductor/verify.toml".to_string(),
        base: "main".to_string(),
        stage: None,
        summary: false,
        defer: false,
        early: false,
        device_on_base: false,
        before_pr: false,
        compute_places: ComputePlaces::of(2),
        passed_suites: None,
        run_id: None,
    };
    run_verify_with(&HOST, &opts, Reporter::silent())
}

#[test]
fn a_check_that_fails_on_a_full_disk_stops_verify_with_no_result_and_no_record() {
    for said in [
        "ld: write failed: No space left on device",
        "error: could not write the build output (os error 28)",
    ] {
        let sc = disk_scratch(&format!("echo '{said}' >&2; exit 1"));
        let command = match verify_all(&sc) {
            VerifyOutcome::DiskFull { command } => command,
            other => panic!("verify ended {other:?}, not on a full disk ({said})"),
        };
        assert!(command.contains("exit 1"), "{command}");
        assert!(
            disk_full_message(&command).starts_with("the disk is full: `"),
            "{}",
            disk_full_message(&command)
        );
        // It stopped there: nothing after it ran, and the stage that hit the full disk and the
        // ones after it were kept for no resume to skip (the build before it passed).
        assert_eq!(sc.ran("test"), 0, "{said}");
        let st = Store::open(&sc.repo).unwrap();
        for stage in [Stage::Lint, Stage::Test] {
            assert!(st.read(&sc.head(), stage).is_none(), "{stage:?}: {said}");
        }
    }
}

#[test]
fn only_a_failed_check_is_taken_for_a_full_disk() {
    // An ordinary failure is a result for the fix agent.
    let sc = disk_scratch("echo 'lint: unused variable' >&2; exit 1");
    match verify_all(&sc) {
        VerifyOutcome::Result(r) => assert!(!r.passed),
        other => panic!("verify ended {other:?}"),
    }
    // A check that passes and only mentions the text is a pass.
    let sc = disk_scratch("echo 'checked: No space left on device is handled'");
    match verify_all(&sc) {
        VerifyOutcome::Result(r) => assert!(r.passed, "{}", r.context),
        other => panic!("verify ended {other:?}"),
    }
    assert_eq!(sc.ran("test"), 1);
}

// --- the live copy of the commands' output (#4472) -------------------------------------------

/// A [`Scratch`] whose `[commands] test` is `cmds`, with a change for the test stage.
fn commands_scratch(cmds: &[&str]) -> Scratch {
    let sc = Scratch::new();
    let list: Vec<String> = cmds.iter().map(|c| json!(c).to_string()).collect();
    sc.write(
        ".conductor/verify.toml",
        &format!("[commands]\ntest = [{}]\n", list.join(", ")),
    );
    sc.write("src/x.c", "int x = 1;\n");
    sc.commit("commands");
    sc
}

/// `--stage test` of `sc` with `progress`, and `--passed-suites` set to `passed_suites`.
fn verify_test(sc: &Scratch, progress: Reporter, passed_suites: Option<&str>) -> VerifyResult {
    let opts = VerifyOptions {
        repo: sc.repo.clone(),
        config: sc.repo.join(".conductor/verify.toml"),
        config_display: ".conductor/verify.toml".to_string(),
        base: "main".to_string(),
        stage: Some(Stage::Test),
        summary: false,
        defer: false,
        early: false,
        device_on_base: false,
        before_pr: false,
        compute_places: ComputePlaces::of(2),
        passed_suites: passed_suites.map(str::to_string),
        run_id: None,
    };
    match run_verify_with(&HOST, &opts, progress) {
        VerifyOutcome::Result(r) => *r,
        other => panic!("verify ended {other:?}"),
    }
}

/// A reporter that prints every progress change into its first sink and copies the commands'
/// output into its second.
fn echoing() -> (Reporter, SharedSink, SharedSink) {
    let (lines, copy) = (SharedSink::default(), SharedSink::default());
    let mut progress = Reporter::with_echo(Box::new(lines.clone()), Box::new(copy.clone()));
    progress.min_gap = Duration::ZERO;
    (progress, lines, copy)
}

/// `r` without what differs between two runs of the same commit: the seconds and the load.
fn comparable(r: &VerifyResult) -> Value {
    let mut v = serde_json::to_value(r).unwrap();
    v["load_at_start"] = Value::Null;
    for list in ["checks", "stages"] {
        for item in v[list].as_array_mut().unwrap() {
            item["seconds"] = json!(0);
        }
    }
    v
}

/// Wait until `sink` has printed something that `done` accepts; all of it so far.
fn wait_for_copy(sink: &SharedSink, seen: &mut String, done: impl Fn(&str) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done(seen) {
        assert!(Instant::now() < deadline, "not copied in time: {seen}");
        std::thread::sleep(Duration::from_millis(20));
        seen.push_str(&sink.take());
    }
}

/// A sink whose writes wait until it is released.
#[derive(Clone, Default)]
struct StuckSink(std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);

impl StuckSink {
    fn release(&self) {
        *self.0 .0.lock().unwrap() = true;
        self.0 .1.notify_all();
    }
}

impl Write for StuckSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut go = self.0 .0.lock().unwrap();
        while !*go {
            go = self.0 .1.wait(go).unwrap();
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A sink that takes a millisecond for each write, and keeps what it got.
#[derive(Clone, Default)]
struct SlowSink(SharedSink);

impl Write for SlowSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        std::thread::sleep(Duration::from_millis(1));
        self.0.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_commands_first_line_is_copied_while_it_still_sleeps() {
    let d = tempfile::tempdir().unwrap();
    let go = d.path().join("go");
    let log = d.path().join("out.log");
    // It waits for `go` (20 s at most, so a failing test doesn't hang).
    let cmd = format!(
        "echo one; n=0; while [ ! -e '{}' ] && [ $n -lt 400 ]; do sleep 0.05; n=$((n+1)); done; echo two",
        go.display()
    );
    let (mut progress, _lines, copy) = echoing();
    progress.start("check", Instant::now());
    let spec = Spec::bash(&cmd, d.path(), exec::clean_env(), log.clone());
    let runner = std::thread::spawn(move || {
        let ended = exec::run_watched(&spec, &mut progress).unwrap();
        progress.finish();
        ended
    });
    let mut seen = String::new();
    wait_for_copy(&copy, &mut seen, |s| s.contains("| one\n"));
    assert!(!seen.contains("| two"), "{seen}");
    assert!(!runner.is_finished(), "the command already ended: {seen}");
    assert!(
        seen.starts_with(&format!("{HEADER_PREFIX}check: bash -c echo one;")),
        "{seen}"
    );
    std::fs::write(&go, "").unwrap();
    assert!(runner.join().unwrap().success());
    seen.push_str(&copy.take());
    assert!(seen.ends_with("| one\n| two\n"), "{seen}");
    // The spool is as it always was.
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "one\ntwo\n");
}

#[test]
fn the_spool_keeps_every_byte_while_the_copy_is_cleaned_and_cut() {
    let cmd = r"printf 'dos\r\nbad\377x\n'; head -c 1048576 /dev/zero | tr '\0' x; echo";
    let mut expected = b"dos\r\nbad\xffx\n".to_vec();
    expected.extend(std::iter::repeat_n(b'x', 1024 * 1024));
    expected.push(b'\n');
    let d = tempfile::tempdir().unwrap();
    let (silent_log, echo_log) = (d.path().join("silent.log"), d.path().join("echo.log"));
    let spec = Spec::bash(cmd, d.path(), exec::clean_env(), silent_log.clone());
    assert!(exec::run(&spec).unwrap().success());
    let (mut progress, _lines, copy) = echoing();
    progress.start("check", Instant::now());
    let spec = Spec::bash(cmd, d.path(), exec::clean_env(), echo_log.clone());
    assert!(exec::run_watched(&spec, &mut progress).unwrap().success());
    progress.finish();
    assert_eq!(std::fs::read(&silent_log).unwrap(), expected);
    assert_eq!(std::fs::read(&echo_log).unwrap(), expected);

    let text = copy.take();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 4, "{lines:?}");
    assert!(lines[0].starts_with(HEADER_PREFIX), "{}", lines[0]);
    assert_eq!(lines[1], "| dos");
    assert_eq!(lines[2], "| bad\u{FFFD}x");
    assert!(lines[3].starts_with("| xxxx"));
    assert!(
        lines[3].ends_with(" bytes cut]"),
        "{}",
        &lines[3][lines[3].len() - 40..]
    );
    assert!(lines[3].len() < ECHO_WRITE_MAX);
}

#[test]
fn markers_in_a_commands_output_change_nothing_and_its_progress_line_still_counts() {
    let own = r#"<<<PROGRESS>>> {"doing":"fake tests","done":1,"total":2}"#;
    let cmd = format!(
        "printf '%s\\n' '<<<FLOW_OUTPUT>>>' '{{\"markers\":[\"x\"],\"context\":\"fake\",\"passed\":true}}' '<<<END_FLOW_OUTPUT>>>' '{} fake'; echo '{own}'; sleep 0.2; exit 1",
        runkon_flow::constants::STOP_MARKER
    );
    // A failing check, so that both runs of the same commit run it.
    let sc = commands_scratch(&[&cmd]);
    let quiet = verify_test(&sc, Reporter::silent(), None);
    let (progress, lines, copy) = echoing();
    let copied = verify_test(&sc, progress, None);
    assert!(!copied.passed);
    assert_eq!(comparable(&copied), comparable(&quiet));

    let text = copy.take();
    assert!(text.contains("| <<<FLOW_OUTPUT>>>\n"), "{text}");
    assert!(text.contains("| FLOW_STOP: fake\n"), "{text}");
    assert!(text.contains(&format!("| {own}\n")), "{text}");
    for line in text.lines() {
        assert!(
            line.starts_with(ECHO_PREFIX) || line.starts_with(HEADER_PREFIX),
            "{line}"
        );
        // As the engine reads them: no marker at the start of a line, not even after white space.
        let t = line.trim();
        for marker in [
            "<<<FLOW_OUTPUT>>>",
            "<<<PROGRESS>>>",
            runkon_flow::constants::STOP_MARKER,
        ] {
            assert!(!t.starts_with(marker), "{line}");
        }
    }
    // Progress still comes from verify's reporter, which passes the valid line on.
    let progress = lines.take();
    assert!(progress.lines().any(|l| l == own), "{progress}");
}

#[test]
fn the_warnings_are_printed_again_after_more_than_64_kib_of_output() {
    let sc = commands_scratch(&["head -c 204800 /dev/zero | tr '\\0' w | fold -w 100"]);
    let (progress, _lines, copy) = echoing();
    let r = verify_test(&sc, progress, Some("not json"));
    assert!(r.passed, "{}", r.context);
    let text = copy.take();
    assert!(text.len() > 200 * 1024, "{}", text.len());
    let warning = "WARNING: --passed-suites not used";
    // The newest 48 KiB, the least the engine keeps of a script's stderr.
    let mut from = text.len() - 48 * 1024;
    while !text.is_char_boundary(from) {
        from += 1;
    }
    let tail = &text[from..];
    let again = tail.find(WARNINGS_AGAIN).expect("the warnings again");
    let last_copy = tail.rfind("\n| ").unwrap();
    assert!(again > last_copy, "{}", &tail[last_copy..]);
    assert!(tail[again..].contains(warning), "{}", &tail[again..]);
    // It was printed before the output too.
    assert!(text.find(warning).unwrap() < text.find("| www").unwrap());
}

#[test]
fn a_stuck_stderr_doesnt_slow_a_command_that_prints_much() {
    let cmd = "head -c 50000000 /dev/zero | tr '\\0' a | fold -w 99";
    let d = tempfile::tempdir().unwrap();
    let (plain_log, stuck_log) = (d.path().join("plain.log"), d.path().join("stuck.log"));
    let t0 = Instant::now();
    let spec = Spec::bash(cmd, d.path(), exec::clean_env(), plain_log.clone());
    assert!(exec::run(&spec).unwrap().success());
    let plain = t0.elapsed();

    let stuck = StuckSink::default();
    let mut progress =
        Reporter::with_echo(Box::new(SharedSink::default()), Box::new(stuck.clone()));
    progress.start("check", Instant::now());
    let t1 = Instant::now();
    let spec = Spec::bash(cmd, d.path(), exec::clean_env(), stuck_log.clone());
    assert!(exec::run_watched(&spec, &mut progress).unwrap().success());
    let copied = t1.elapsed();
    let t2 = Instant::now();
    progress.finish();
    let finish = t2.elapsed();
    stuck.release();

    assert!(
        copied < plain * 3 + Duration::from_secs(2),
        "{copied:?} with the copy, {plain:?} without"
    );
    assert!(
        finish < ECHO_FLUSH_GRACE + Duration::from_secs(2),
        "{finish:?}"
    );
    let size = |p: &std::path::Path| std::fs::metadata(p).unwrap().len();
    assert!(size(&plain_log) > 50_000_000);
    assert_eq!(size(&stuck_log), size(&plain_log));
}

#[test]
fn output_a_slow_stderr_cant_take_is_dropped_with_a_line_that_says_so() {
    let cmd = "head -c 20000000 /dev/zero | tr '\\0' s | fold -w 99";
    let d = tempfile::tempdir().unwrap();
    let log = d.path().join("out.log");
    let slow = SlowSink::default();
    let mut progress = Reporter::with_echo(Box::new(SharedSink::default()), Box::new(slow.clone()));
    progress.start("check", Instant::now());
    let spec = Spec::bash(cmd, d.path(), exec::clean_env(), log.clone());
    assert!(exec::run_watched(&spec, &mut progress).unwrap().success());
    progress.finish();
    let text = slow.0.take();
    assert!(
        text.contains("of output not shown here]"),
        "{}",
        &text[text.len().saturating_sub(300)..]
    );
    assert!(text.len() < 20_000_000, "{}", text.len());
    assert!(std::fs::metadata(&log).unwrap().len() > 20_000_000);
}

#[test]
fn a_silent_command_prints_only_its_header_and_a_printing_one_keeps_printing() {
    let d = tempfile::tempdir().unwrap();
    // Silent: after the header and the check's first progress line, nothing, so the step's last
    // output stays where it was and the stalled rule (#4123) can see it.
    let (mut progress, lines, copy) = echoing();
    progress.start("check", Instant::now());
    let spec = Spec::bash(
        "sleep 1.5",
        d.path(),
        exec::clean_env(),
        d.path().join("a.log"),
    );
    assert!(exec::run_watched(&spec, &mut progress).unwrap().success());
    progress.finish();
    assert_eq!(
        copy.take(),
        format!("{HEADER_PREFIX}check: bash -c sleep 1.5\n")
    );
    assert_eq!(lines.take().lines().count(), 1);

    // Printing: its lines arrive all through the run.
    let (mut progress, _lines, copy) = echoing();
    progress.start("check", Instant::now());
    let spec = Spec::bash(
        "for i in 1 2 3 4 5 6 7 8 9 10; do echo tick $i; sleep 0.15; done",
        d.path(),
        exec::clean_env(),
        d.path().join("b.log"),
    );
    let runner = std::thread::spawn(move || {
        let ended = exec::run_watched(&spec, &mut progress).unwrap();
        progress.finish();
        ended
    });
    let mut seen = String::new();
    let mut grew = 0;
    let mut ticks = 0;
    while !runner.is_finished() {
        std::thread::sleep(Duration::from_millis(50));
        seen.push_str(&copy.take());
        let now = seen.matches("| tick").count();
        if now > ticks {
            grew += 1;
            ticks = now;
        }
    }
    assert!(runner.join().unwrap().success());
    seen.push_str(&copy.take());
    assert_eq!(seen.matches("| tick").count(), 10, "{seen}");
    assert!(grew >= 3, "the copy came in {grew} bursts: {seen}");
}

#[test]
fn a_background_processs_late_output_is_in_its_spool_but_not_in_the_next_commands_copy() {
    let d = tempfile::tempdir().unwrap();
    let (first_log, second_log) = (d.path().join("1.log"), d.path().join("2.log"));
    let (mut progress, _lines, copy) = echoing();
    progress.start("first", Instant::now());
    // It prints `late` after the drain grace, while the next command runs.
    let spec = Spec::bash(
        "(sleep 3; echo late) & echo first",
        d.path(),
        exec::clean_env(),
        first_log.clone(),
    );
    assert!(exec::run_watched(&spec, &mut progress).unwrap().success());
    progress.start("second", Instant::now());
    let spec = Spec::bash(
        "sleep 2.5; echo second",
        d.path(),
        exec::clean_env(),
        second_log.clone(),
    );
    assert!(exec::run_watched(&spec, &mut progress).unwrap().success());
    progress.finish();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !std::fs::read_to_string(&first_log)
        .unwrap()
        .contains("late")
    {
        assert!(Instant::now() < deadline, "late never came");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        std::fs::read_to_string(&first_log).unwrap(),
        "first\nlate\n"
    );
    let text = copy.take();
    assert!(text.contains("| first\n"), "{text}");
    assert!(text.contains("| second\n"), "{text}");
    assert!(!text.contains("| late"), "{text}");
}

#[test]
fn a_failing_checks_result_for_the_fix_agents_is_the_same_with_the_copy() {
    let sc = commands_scratch(&[
        "echo 'error[E0425]: cannot find value `x` in this scope'; echo '  --> src/x.rs:1:1' >&2; exit 1",
        "echo fine",
    ]);
    let quiet = verify_test(&sc, Reporter::silent(), None);
    let (progress, _lines, copy) = echoing();
    let copied = verify_test(&sc, progress, None);
    assert!(!copied.passed);
    assert_eq!(comparable(&copied), comparable(&quiet));
    assert!(copy.take().contains("| error[E0425]"));
}

#[test]
fn a_full_disk_stops_verify_with_the_same_command_with_the_copy() {
    let said = "ld: write failed: No space left on device";
    let quiet = match verify_all(&disk_scratch(&format!("echo '{said}' >&2; exit 1"))) {
        VerifyOutcome::DiskFull { command } => command,
        other => panic!("verify ended {other:?}"),
    };
    let sc = disk_scratch(&format!("echo '{said}' >&2; exit 1"));
    let (progress, _lines, copy) = echoing();
    let opts = VerifyOptions {
        repo: sc.repo.clone(),
        config: sc.repo.join(".conductor/verify.toml"),
        config_display: ".conductor/verify.toml".to_string(),
        base: "main".to_string(),
        stage: None,
        summary: false,
        defer: false,
        early: false,
        device_on_base: false,
        before_pr: false,
        compute_places: ComputePlaces::of(2),
        passed_suites: None,
        run_id: None,
    };
    let command = match run_verify_with(&HOST, &opts, progress) {
        VerifyOutcome::DiskFull { command } => command,
        other => panic!("verify ended {other:?}"),
    };
    // The step's error text is made from it.
    assert_eq!(disk_full_message(&command), disk_full_message(&quiet));
    // The copy ended before verify returned, so the CLI's own line comes after it.
    let text = copy.take();
    assert!(text.contains(&format!("| {said}\n")), "{text}");
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(copy.take(), "");
}

/// The numbers for the PR (#4472): 100 MB through the runner with and without the copy, the
/// copy going to a sink that takes everything. `cargo test -p conductor-verify --lib --
/// --ignored --nocapture the_copy_of_100_mb`.
#[test]
#[ignore]
fn the_copy_of_100_mb_costs_little() {
    let cmd = "head -c 100000000 /dev/urandom | base64";
    let d = tempfile::tempdir().unwrap();
    let mut plain = Vec::new();
    let mut copied = Vec::new();
    for _ in 0..5 {
        let t0 = Instant::now();
        let spec = Spec::bash(cmd, d.path(), exec::clean_env(), d.path().join("p.log"));
        assert!(exec::run(&spec).unwrap().success());
        plain.push(t0.elapsed());
        let mut progress =
            Reporter::with_echo(Box::new(std::io::sink()), Box::new(std::io::sink()));
        progress.start("check", Instant::now());
        let t1 = Instant::now();
        let spec = Spec::bash(cmd, d.path(), exec::clean_env(), d.path().join("c.log"));
        assert!(exec::run_watched(&spec, &mut progress).unwrap().success());
        progress.finish();
        copied.push(t1.elapsed());
    }
    plain.sort();
    copied.sort();
    eprintln!(
        "100 MB: median {:?} without the copy, {:?} with it; load {}",
        plain[2],
        copied[2],
        load_avg_1m()
    );
}

// --- near script tests before the PR (#4773) ------------------------------------------------

/// A scratch repo with pipeline script tests: `.conductor/scripts/a.sh` with its tests
/// `test-a.sh` and `test-a-more.sh`, `test-b.sh` that runs `a.sh` and `helper.sh`, `test-c.sh`,
/// and the rule check `test-script-lint.sh` when `rule_check`. Its run.sh logs
/// `script-tests <files>`. `top` is put before the config.
fn near_scratch(top: &str, rule_check: bool) -> Scratch {
    let sc = Scratch::new();
    sc.git(&["checkout", "-q", "main"]);
    sc.write(
        ".conductor/verify.toml",
        &format!("{top}\n{}", sc.config_text("")),
    );
    sc.write(
        ".conductor/tests/run.sh",
        &format!(
            "echo \"script-tests $*\" >> '{}'\necho 'passed: 1, failed: 0'\n",
            sc.log.display()
        ),
    );
    sc.write(".conductor/scripts/a.sh", "echo a\n");
    sc.write(".conductor/scripts/helper.sh", "echo h\n");
    sc.write(".conductor/tests/test-a.sh", "bash \"$SCRIPTS/a.sh\"\n");
    sc.write(
        ".conductor/tests/test-a-more.sh",
        "bash \"$SCRIPTS/a.sh\"\n",
    );
    sc.write(
        ".conductor/tests/test-b.sh",
        "bash \"$SCRIPTS/a.sh\"\nbash \"$SCRIPTS/helper.sh\"\n",
    );
    sc.write(".conductor/tests/test-c.sh", "echo c\n");
    if rule_check {
        sc.write(".conductor/tests/test-script-lint.sh", "echo lint\n");
    }
    sc.commit("script tests");
    sc.git(&["checkout", "-q", "feat"]);
    sc.git(&["rebase", "-q", "main"]);
    sc
}

const NEAR: &str = "script_tests_before_pr = \"near\"\nchecks_after_review = \"quick\"";

/// `--stage test`, with or without `--before-pr`.
fn run_test_stage(sc: &Scratch, before_pr: bool) -> VerifyResult {
    let opts = VerifyOptions {
        repo: sc.repo.clone(),
        config: sc.repo.join(".conductor/verify.toml"),
        config_display: ".conductor/verify.toml".to_string(),
        base: "main".to_string(),
        stage: Some(Stage::Test),
        summary: false,
        defer: false,
        early: false,
        device_on_base: false,
        before_pr,
        compute_places: ComputePlaces::of(2),
        passed_suites: None,
        run_id: None,
    };
    match run_verify_with(&HOST, &opts, Reporter::silent()) {
        VerifyOutcome::Result(r) => *r,
        other => panic!("verify ended {other:?}"),
    }
}

/// The file lists run.sh got, one per run.
fn script_runs(sc: &Scratch) -> Vec<String> {
    std::fs::read_to_string(&sc.log)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.strip_prefix("script-tests "))
        .map(str::to_string)
        .collect()
}

fn change(sc: &Scratch, path: &str) {
    sc.write(path, "echo changed\n");
    sc.commit("change");
}

#[test]
fn before_the_pr_with_near_only_the_near_files_run_and_nothing_is_kept() {
    let sc = near_scratch(NEAR, true);
    change(&sc, ".conductor/scripts/a.sh");
    let r = run_test_stage(&sc, true);
    assert!(r.passed, "{}", r.context);
    assert_eq!(
        script_runs(&sc),
        s(&["test-a-more.sh test-a.sh test-script-lint.sh"])
    );
    let c = check(&r, script_near::NAME);
    assert_eq!(c.status, "pass");
    assert!(
        c.summary
            .starts_with("3 near files passed; 1 left to CI; passed: 1, failed: 0; RUN_JOBS="),
        "{}",
        c.summary
    );
    assert!(
        !r.checks.iter().any(|c| c.name == "pipeline script tests"),
        "{:?}",
        r.checks
    );
    let rec = sc.record(Stage::Test);
    assert!(rec.memo.is_none(), "no stage memo");
    assert!(rec.script_tests.is_none(), "no script memo");
    let v = serde_json::to_value(&r).unwrap();
    assert_eq!(
        schema::check_result(&v, &source(), "verify-test", Some(Stage::Test)),
        Ok(())
    );
}

#[test]
fn after_a_near_pass_a_verify_on_the_same_commit_runs_every_affected_file() {
    let sc = near_scratch(NEAR, true);
    change(&sc, ".conductor/scripts/a.sh");
    run_test_stage(&sc, true);
    let r = run_test_stage(&sc, false);
    assert!(r.passed, "{}", r.context);
    assert_eq!(
        script_runs(&sc),
        s(&[
            "test-a-more.sh test-a.sh test-script-lint.sh",
            "test-a-more.sh test-a.sh test-b.sh"
        ])
    );
    assert_eq!(check(&r, "pipeline script tests").status, "pass");
    assert!(sc.record(Stage::Test).memo.is_some(), "a full pass is kept");
}

#[test]
fn without_the_setting_before_pr_changes_nothing() {
    for top in ["", "script_tests_before_pr = \"affected\""] {
        let sc = near_scratch(top, true);
        change(&sc, ".conductor/scripts/a.sh");
        let r = run_test_stage(&sc, true);
        assert!(r.passed, "{}", r.context);
        assert_eq!(
            script_runs(&sc),
            s(&["test-a-more.sh test-a.sh test-b.sh"]),
            "{top}"
        );
        let c = check(&r, "pipeline script tests");
        assert!(
            c.summary.starts_with("passed: 1, failed: 0; 3 of "),
            "{}",
            c.summary
        );
        assert!(
            sc.record(Stage::Test).memo.is_some(),
            "{top}: the pass is kept"
        );
        // A later run on the same commit skips the stage, as before.
        run_test_stage(&sc, true);
        assert_eq!(script_runs(&sc).len(), 1, "{top}");
    }
}

#[test]
fn with_the_setting_a_verify_without_before_pr_runs_every_affected_file() {
    let sc = near_scratch(NEAR, true);
    change(&sc, ".conductor/scripts/a.sh");
    let r = run_test_stage(&sc, false);
    assert_eq!(script_runs(&sc), s(&["test-a-more.sh test-a.sh test-b.sh"]));
    assert_eq!(check(&r, "pipeline script tests").status, "pass");
    assert!(sc.record(Stage::Test).memo.is_some());
}

#[test]
fn when_every_affected_file_is_near_the_check_runs_under_its_own_name() {
    let sc = near_scratch(NEAR, true);
    change(&sc, ".conductor/tests/test-c.sh");
    let r = run_test_stage(&sc, true);
    assert_eq!(script_runs(&sc), s(&["test-c.sh"]));
    assert_eq!(check(&r, "pipeline script tests").status, "pass");
    assert!(sc.record(Stage::Test).memo.is_some(), "a real pass is kept");
}

#[test]
fn with_nothing_near_no_script_test_runs_and_nothing_is_kept() {
    let sc = near_scratch(NEAR, false);
    change(&sc, ".conductor/scripts/helper.sh");
    let r = run_test_stage(&sc, true);
    assert!(r.passed, "{}", r.context);
    assert!(script_runs(&sc).is_empty(), "{:?}", script_runs(&sc));
    let c = check(&r, script_near::NAME);
    assert_eq!(
        (c.status.as_str(), c.summary.as_str()),
        ("skipped", "no near files; 1 left to CI")
    );
    assert!(sc.record(Stage::Test).memo.is_none());
    run_test_stage(&sc, false);
    assert_eq!(script_runs(&sc), s(&["test-b.sh"]));
}

// --- pipeline command order (#4752) ---------------------------------------------------------

/// A [`Scratch`] whose `main` documents `pipeline verify` in the CLI reference, then the `feat`
/// branch rebased on it.
fn scratch_with_cli_doc() -> Scratch {
    let sc = Scratch::new();
    sc.git(&["checkout", "-q", "main"]);
    sc.write(
        crate::pipeline::command_order::CLI_DOC,
        "# conductor pipeline\n\n## conductor pipeline verify\n",
    );
    sc.commit("cli doc");
    sc.git(&["checkout", "-q", "feat"]);
    sc.git(&["rebase", "-q", "main"]);
    sc
}

fn command_order_check(r: &VerifyResult) -> Option<&result::CheckRecord> {
    r.checks
        .iter()
        .find(|c| c.name == crate::pipeline::command_order::CHECK_NAME)
}

#[test]
fn a_pr_that_adds_a_subcommand_and_calls_it_from_a_script_fails_its_first_verify() {
    let sc = scratch_with_cli_doc();
    sc.write(
        crate::pipeline::command_order::CLI_DOC,
        "# conductor pipeline\n\n## conductor pipeline verify\n\n## conductor pipeline review-body\n",
    );
    sc.write(
        ".conductor/scripts/submit-review.sh",
        "pipeline_conductor pipeline review-body\n",
    );
    sc.commit("add review-body and call it");
    let r = sc.run(Stage::Lint);
    assert!(!r.passed, "{}", r.context);
    let c = command_order_check(&r).expect("the check ran");
    assert_eq!(c.status, "fail");
    assert_eq!(
        c.summary,
        "pipeline command order: review-body is new in this PR and submit-review.sh already calls it. Merge the command first, and the scripts that call it in a ticket of their own."
    );
    assert!(
        r.failures.iter().any(|f| f == "pipeline command order"),
        "{:?}",
        r.failures
    );
}

#[test]
fn a_pr_that_only_adds_a_subcommand_or_only_calls_one_the_base_has_passes_verify() {
    // Only adds it.
    let sc = scratch_with_cli_doc();
    sc.write(
        crate::pipeline::command_order::CLI_DOC,
        "# conductor pipeline\n\n## conductor pipeline verify\n\n## conductor pipeline review-body\n",
    );
    sc.commit("add review-body");
    let r = sc.run(Stage::Lint);
    assert!(r.passed, "{}", r.context);
    assert!(
        command_order_check(&r).is_none(),
        "no changed script: no check"
    );
    // Only calls one the base has.
    let sc = scratch_with_cli_doc();
    sc.write(
        ".conductor/scripts/verify.sh",
        "exec conductor pipeline verify\n",
    );
    sc.commit("call verify");
    let r = sc.run(Stage::Lint);
    assert!(r.passed, "{}", r.context);
    assert_eq!(
        command_order_check(&r).map(|c| c.status.as_str()),
        Some("pass")
    );
}
