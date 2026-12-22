//! The flaky-test rerun (#3485), ported from verify.sh: after the per-crate nextest pass, the
//! test fns the diff adds or changes are rerun `reruns` more times with `--retries 0`, for the
//! crates whose main nextest run passed, so a timing-dependent new test fails here and not in
//! CI.

use std::collections::BTreeSet;
use std::path::Path;

use regex_lite::Regex;

/// The test fns under `krate/` (the crate *name* as a directory, as verify.sh matched it)
/// whose lines overlap a changed line range of the diff against `merge_base`, sorted and
/// unique. An untracked file counts as wholly changed. A test starts at its `#[test]`-style
/// attribute and ends at the closing brace at the fn's indentation, or at the next test
/// attribute or EOF. The second list names the files whose `git diff` failed.
pub fn changed_tests(
    repo: &Path,
    krate: &str,
    merge_base: &str,
    changed: &[String],
) -> (Vec<String>, Vec<String>) {
    let mut names: BTreeSet<String> = BTreeSet::new();
    let mut diff_failed: Vec<String> = Vec::new();
    let prefix = format!("{krate}/");
    for f in changed {
        if !(f.starts_with(&prefix) && f.ends_with(".rs")) {
            continue;
        }
        let path = repo.join(f);
        if !path.is_file() {
            continue;
        }
        let tracked = std::process::Command::new("git")
            .args(["ls-files", "--error-unmatch", "--", f])
            .current_dir(repo)
            .output()
            .is_ok_and(|o| o.status.success());
        let ranges: Vec<(u64, u64)> = if tracked {
            let out = std::process::Command::new("git")
                .args(["diff", "-U0", merge_base, "--", f])
                .current_dir(repo)
                .output();
            match out {
                Ok(o) if o.status.success() => hunk_ranges(&String::from_utf8_lossy(&o.stdout)),
                _ => {
                    // Not "no tests changed": the caller records a skipped check.
                    eprintln!(
                        "WARNING: git diff failed for {f}; its changed tests can't be selected"
                    );
                    diff_failed.push(f.clone());
                    continue;
                }
            }
        } else {
            vec![(1, 999_999_999)]
        };
        if ranges.is_empty() {
            continue;
        }
        let text = match std::fs::read(&path) {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(_) => continue,
        };
        names.extend(tests_in(&text, &ranges));
    }
    (names.into_iter().collect(), diff_failed)
}

/// The `+start,count` ranges of a `git diff -U0`: `(start, start + max(count, 1) - 1)`, a
/// missing count meaning 1 (`^@@ -[0-9,]+ \+([0-9]+)(,([0-9]+))? @@`).
pub fn hunk_ranges(diff: &str) -> Vec<(u64, u64)> {
    let re = Regex::new(r"^@@ -[0-9,]+ \+([0-9]+)(,([0-9]+))? @@").expect("a valid regex");
    diff.lines()
        .filter_map(|l| {
            let c = re.captures(l)?;
            let start: u64 = c[1].parse().ok()?;
            let d: u64 = c
                .get(3)
                .and_then(|m| m.as_str().parse().ok())
                .unwrap_or(1)
                .max(1);
            Some((start, start + d - 1))
        })
        .collect()
}

/// The names of the test fns in `text` whose span overlaps one of `ranges` (1-based lines),
/// as verify.sh's awk found them.
pub fn tests_in(text: &str, ranges: &[(u64, u64)]) -> Vec<String> {
    // /^[[:space:]]*#\[([A-Za-z_]+::)*test(\(.*\))?\]/
    let attr = Regex::new(r"^\s*#\[([A-Za-z_]+::)*test(\(.*\))?\]").expect("a valid regex");
    // pending && /(^|[[:space:]])fn[[:space:]]+[A-Za-z_]/
    let fn_line = Regex::new(r"(^|\s)fn\s+[A-Za-z_]").expect("a valid regex");
    // sub(/^.*[[:space:]]fn[[:space:]]+/, "", " " $0); match(l, /^[A-Za-z0-9_]+/)
    let fn_name = Regex::new(r"^.*\sfn\s+([A-Za-z0-9_]+)").expect("a valid regex");
    let mut out = Vec::new();
    let mut name = String::new();
    let mut ind = String::new();
    let mut inbody = false;
    let mut pending = false;
    let mut start: u64 = 0;
    let flush =
        |name: &mut String, inbody: &mut bool, start: u64, endl: u64, out: &mut Vec<String>| {
            if !name.is_empty() && ranges.iter().any(|(lo, hi)| *lo <= endl && *hi >= start) {
                out.push(name.clone());
            }
            name.clear();
            *inbody = false;
        };
    let mut nr: u64 = 0;
    for line in text.lines() {
        nr += 1;
        if attr.is_match(line) {
            if inbody {
                flush(&mut name, &mut inbody, start, nr - 1, &mut out);
            }
            pending = true;
            start = nr;
            continue;
        }
        if pending && fn_line.is_match(line) {
            let spaced = format!(" {line}");
            name = fn_name
                .captures(&spaced)
                .map(|c| c[1].to_string())
                .unwrap_or_default();
            ind = line
                .chars()
                .take_while(|c| c.is_ascii_whitespace())
                .collect();
            inbody = true;
            pending = false;
            continue;
        }
        if inbody && line == format!("{ind}}}") {
            flush(&mut name, &mut inbody, start, nr, &mut out);
        }
    }
    if inbody {
        flush(&mut name, &mut inbody, start, nr, &mut out);
    }
    out
}

/// The nextest filter that selects `names` only: `test(/(^|::)(a|b)$/)`.
pub fn filter_expr(names: &[String]) -> String {
    format!("test(/(^|::)({})$/)", names.join("|"))
}

/// The rerun's settings: `[flaky]`, with `VERIFY_RERUNS`, `VERIFY_RERUN_MAX_TESTS` and
/// `VERIFY_RERUN_BUDGET` winning when set to a whole number.
pub fn settings(cfg: &crate::pipeline::verify_config::FlakySettings) -> (u32, u32, u64) {
    let env = |k: &str| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
    };
    (
        env("VERIFY_RERUNS").map_or(cfg.reruns, |v| v as u32),
        env("VERIFY_RERUN_MAX_TESTS").map_or(cfg.max_tests, |v| v as u32),
        env("VERIFY_RERUN_BUDGET").unwrap_or(cfg.budget_secs),
    )
}
