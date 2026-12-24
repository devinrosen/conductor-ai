//! Compares the Rust and cargo-nextest versions CI uses with the pinned ones (#4370).
//!
//! `rust-toolchain.toml` pins Rust and `.config/nextest.toml` the oldest nextest. `ci.yml` must
//! install exactly that nextest and select no Rust toolchain of its own, not even the pinned one,
//! so that the version stands in one place. How to raise them: `docs/development.md`, "Rust and
//! nextest versions".

use regex_lite::Regex;
use serde_yml::Value;

const CI_YML: &str = include_str!("../../.github/workflows/ci.yml");
const NEXTEST_TOML: &str = include_str!("../../.config/nextest.toml");
const TOOLCHAIN_TOML: &str = include_str!("../../rust-toolchain.toml");

/// What a `run` script must not do, with the reason the problem gives.
const FORBIDDEN_IN_RUN: [(&str, &str); 5] = [
    (
        r"\bcargo\s+b?install\b[^\n;&|]*\bcargo-nextest\b",
        "installs nextest without the install action",
    ),
    (
        r"\bcargo\s+nextest\s+self\s+update\b",
        "updates nextest to another version",
    ),
    (
        r"\brustup\s+(-\S+\s+)*(toolchain\s+install|install|default|override|update|run)\b",
        "selects a Rust toolchain with rustup",
    ),
    (
        r"\b(cargo|rustc|rustdoc|rustfmt|rustup)(-\w+)?\s+\+\S",
        "selects a Rust toolchain with +<toolchain>",
    ),
    (
        r"\bRUSTUP_TOOLCHAIN=",
        "selects a Rust toolchain with RUSTUP_TOOLCHAIN",
    ),
];

/// Every way the three files disagree, empty when they agree.
fn problems(ci: &str, nextest_toml: &str, toolchain_toml: &str) -> Vec<String> {
    let mut found = Vec::new();

    let toolchain: toml::Value = toml::from_str(toolchain_toml).expect("rust-toolchain.toml");
    let channel = toolchain
        .get("toolchain")
        .and_then(|t| t.get("channel"))
        .and_then(|c| c.as_str())
        .unwrap_or("");
    if !is_exact_version(channel) {
        found.push(format!(
            "rust-toolchain.toml: channel `{channel}` is not an exact X.Y.Z version"
        ));
    }

    let nextest: toml::Value = toml::from_str(nextest_toml).expect("nextest.toml");
    let required = nextest
        .get("nextest-version")
        .and_then(|v| v.get("required"))
        .and_then(|r| r.as_str())
        .unwrap_or("");
    if !is_exact_version(required) {
        found.push(format!(
            "nextest.toml: nextest-version.required `{required}` is not an exact X.Y.Z version"
        ));
    }

    let forbidden: Vec<(Regex, &str)> = FORBIDDEN_IN_RUN
        .iter()
        .map(|(pattern, reason)| (Regex::new(pattern).expect(pattern), *reason))
        .collect();
    let ci: Value = serde_yml::from_str(ci).expect("ci.yml");
    check_env(&ci, "ci.yml", &mut found);

    let mut installs = 0;
    let jobs = ci.get("jobs").and_then(Value::as_mapping).expect("jobs");
    for (job_id, job) in jobs {
        let job_id = job_id.as_str().unwrap_or("?");
        check_env(job, &format!("job {job_id}"), &mut found);
        let steps = job.get("steps").and_then(Value::as_sequence);
        for step in steps.into_iter().flatten() {
            let at = format!("job {job_id}, step `{}`", step_label(step));
            check_env(step, &at, &mut found);
            if let Some(uses) = step.get("uses").and_then(Value::as_str) {
                installs += check_uses(uses, step, required, &at, &mut found);
            }
            if let Some(run) = step.get("run").and_then(Value::as_str) {
                let script = shell_code(run);
                for (pattern, reason) in &forbidden {
                    if pattern.is_match(&script) {
                        found.push(format!("{at}: {reason}"));
                    }
                }
            }
        }
    }
    if installs == 0 {
        found.push("ci.yml: no step installs nextest with the install action".to_string());
    }
    found
}

fn is_exact_version(version: &str) -> bool {
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

/// `RUSTUP_TOOLCHAIN` in the `env` of a workflow, job or step.
fn check_env(node: &Value, at: &str, found: &mut Vec<String>) {
    if node
        .get("env")
        .and_then(|env| env.get("RUSTUP_TOOLCHAIN"))
        .is_some()
    {
        found.push(format!("{at}: env sets RUSTUP_TOOLCHAIN"));
    }
}

/// Checks a step's action and returns how many times it installs nextest.
fn check_uses(
    uses: &str,
    step: &Value,
    required: &str,
    at: &str,
    found: &mut Vec<String>,
) -> usize {
    let (action, git_ref) = uses.split_once('@').unwrap_or((uses, ""));
    if action.contains("toolchain") {
        found.push(format!("{at}: `{action}` selects a Rust toolchain"));
    }
    if action != "taiki-e/install-action" {
        return 0;
    }
    let mut installs = 0;
    if matches!(git_ref, "nextest" | "cargo-nextest") {
        installs += 1;
        found.push(format!(
            "{at}: `{uses}` installs the newest nextest, not {required}"
        ));
    }
    let tools = step
        .get("with")
        .and_then(|with| with.get("tool"))
        .and_then(Value::as_str)
        .unwrap_or("");
    for tool in tools.split([',', ' ', '\n']) {
        let (name, version) = tool.split_once('@').unwrap_or((tool, ""));
        if !matches!(name, "nextest" | "cargo-nextest") {
            continue;
        }
        installs += 1;
        if version != required {
            found.push(format!(
                "{at}: installs `{tool}`, but .config/nextest.toml requires {required}"
            ));
        }
    }
    installs
}

/// The step's name, or else its action or the first line of its script.
fn step_label(step: &Value) -> &str {
    ["name", "uses", "run"]
        .iter()
        .find_map(|key| step.get(*key).and_then(Value::as_str))
        .and_then(|text| text.lines().next())
        .unwrap_or("?")
}

/// The script with continued lines joined and without its comment lines.
fn shell_code(run: &str) -> String {
    run.replace("\\\n", " ")
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n")
}

const GOOD_NEXTEST: &str = r#"nextest-version = { required = "0.9.152" }"#;
const GOOD_TOOLCHAIN: &str = "[toolchain]\nchannel = \"1.99.1\"\n";
const GOOD_INSTALL: &str = "{uses: taiki-e/install-action@abc, with: {tool: nextest@0.9.152}}";

/// The problems of a one-job workflow with a correct nextest install and `step`.
fn problems_with_step(step: &str) -> Vec<String> {
    let ci = format!("jobs:\n  t:\n    steps:\n      - {GOOD_INSTALL}\n      - {step}\n");
    problems(&ci, GOOD_NEXTEST, GOOD_TOOLCHAIN)
}

#[track_caller]
fn assert_one(found: &[String], expected: &str) {
    assert!(
        found.len() == 1 && found[0].contains(expected),
        "expected one problem with {expected:?}, got {found:#?}"
    );
}

#[test]
fn ci_uses_the_pinned_versions() {
    let found = problems(CI_YML, NEXTEST_TOML, TOOLCHAIN_TOML);
    assert!(
        found.is_empty(),
        "docs/development.md, \"Rust and nextest versions\":\n{}",
        found.join("\n")
    );
}

#[test]
fn steps_that_select_nothing_are_fine() {
    for step in [
        "{run: rustc --version}",
        "{run: cargo nextest --version}",
        "{run: rustup show active-toolchain}",
        "{run: \"# not cargo +nightly\\ncargo test\"}",
        "{uses: taiki-e/install-action@abc, with: {tool: cargo-deny}}",
        "{uses: taiki-e/install-action@abc, with: {tool: \"cargo-deny, cargo-nextest@0.9.152\"}}",
    ] {
        let found = problems_with_step(step);
        assert!(found.is_empty(), "{step}: {found:#?}");
    }
}

#[test]
fn another_nextest_version_is_a_problem() {
    for tool in [
        "nextest@0.9.133",
        "nextest",
        "cargo-nextest",
        "\"cargo-deny,nextest@0.9\"",
    ] {
        let step = format!("{{uses: taiki-e/install-action@abc, with: {{tool: {tool}}}}}");
        assert_one(&problems_with_step(&step), "requires 0.9.152");
    }
}

#[test]
fn nextest_installed_another_way_is_a_problem() {
    for (step, expected) in [
        (
            "{uses: taiki-e/install-action@nextest}",
            "installs the newest nextest",
        ),
        (
            "{run: cargo install --locked cargo-nextest}",
            "without the install action",
        ),
        (
            "{run: \"cargo install \\\\\\n  cargo-nextest\"}",
            "without the install action",
        ),
        ("{run: cargo nextest self update}", "updates nextest"),
    ] {
        assert_one(&problems_with_step(step), expected);
    }
}

#[test]
fn no_nextest_install_is_a_problem() {
    let ci = "jobs:\n  t:\n    steps:\n      - {run: cargo test}\n";
    let found = problems(ci, GOOD_NEXTEST, GOOD_TOOLCHAIN);
    assert_one(&found, "no step installs nextest");
}

#[test]
fn a_run_that_selects_a_toolchain_is_a_problem() {
    for run in [
        "rustup toolchain install 1.99.1",
        "rustup install nightly",
        "rustup default stable",
        "rustup override set stable",
        "rustup update",
        "rustup run nightly cargo test",
        "cargo +nightly fmt",
        "rustc +stable --version",
        "rustfmt +nightly src/lib.rs",
        "RUSTUP_TOOLCHAIN=stable cargo test",
        "echo RUSTUP_TOOLCHAIN=stable >> $GITHUB_ENV",
    ] {
        let found = problems_with_step(&format!("{{name: Pick, run: \"{run}\"}}"));
        assert_one(&found, "job t, step `Pick`: selects a Rust toolchain");
    }
}

#[test]
fn a_toolchain_action_is_a_problem() {
    let found = problems_with_step("{uses: dtolnay/rust-toolchain@stable}");
    assert_one(&found, "`dtolnay/rust-toolchain` selects a Rust toolchain");
}

#[test]
fn rustup_toolchain_in_an_env_is_a_problem() {
    let env = "env: {RUSTUP_TOOLCHAIN: stable}";
    let steps = format!("steps: [{GOOD_INSTALL}]");
    for (ci, at) in [
        (format!("{env}\njobs:\n  t:\n    {steps}\n"), "ci.yml:"),
        (format!("jobs:\n  t:\n    {env}\n    {steps}\n"), "job t:"),
    ] {
        let found = problems(&ci, GOOD_NEXTEST, GOOD_TOOLCHAIN);
        assert_one(&found, &format!("{at} env sets RUSTUP_TOOLCHAIN"));
    }
    let found = problems_with_step(&format!("{{name: Test, run: cargo test, {env}}}"));
    assert_one(&found, "step `Test`: env sets RUSTUP_TOOLCHAIN");
}

#[test]
fn a_pin_that_is_not_an_exact_version_is_a_problem() {
    let ci = format!("jobs:\n  t:\n    steps: [{GOOD_INSTALL}]\n");
    for channel in ["stable", "1.99", "nightly-2026-12-01"] {
        let toolchain = format!("[toolchain]\nchannel = \"{channel}\"\n");
        let found = problems(&ci, GOOD_NEXTEST, &toolchain);
        assert_one(&found, &format!("channel `{channel}` is not an exact"));
    }
    let found = problems(&ci, "[profile.default]\n", GOOD_TOOLCHAIN);
    assert!(
        found[0].contains("nextest-version.required"),
        "a missing nextest-version is reported: {found:#?}"
    );
}
