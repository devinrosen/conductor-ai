//! Whether a repo may set `checks_after_review = "quick"` in verify.toml (#4367), which was
//! `after_review` before #4605.
//!
//! The setting leaves the full tests after a review fix and after a base merge to CI. That is
//! only safe where CI runs on the repo's PRs and says what it ran, with a step named
//! `ran: <check>` (#4364). Both are read from the checkout's files, without a call to GitHub.
//! The parser of verify.toml sees only that file's text, so the rule is here. `conductor
//! pipeline verify-config`, `conductor pipeline quick-check` and `conductor workflow validate`
//! apply it.
//!
//! `script_tests_before_pr = "near"` (#4773) leaves the pipeline script tests away from the
//! change to CI before the PR opens. Only `checks_after_review = "quick"` makes the run wait for
//! CI's result before it ends as approved, so "near" needs it; the rule is here so that the same
//! callers refuse it.

use std::path::{Path, PathBuf};

use serde_yml::Value;

use super::pin::read_pipeline_toml;
use super::verify_config::{AfterReview, ScriptTestsBeforePr, VerifyConfig, VERIFY_CONFIG_PATH};

const WORKFLOWS: &str = ".github/workflows";
/// The name prefix of a CI step that says which check its job ran (#4364).
const RAN: &str = "ran: ";

/// The repo root of the verify.toml `path`: the folder that holds its `.conductor/`, else the
/// current directory (a config file elsewhere, as `VERIFY_CONFIG` allows).
pub fn repo_root_of(path: &Path) -> PathBuf {
    let here = || PathBuf::from(".");
    if !path.ends_with(VERIFY_CONFIG_PATH) {
        return here();
    }
    match path.ancestors().nth(2) {
        Some(root) if !root.as_os_str().is_empty() => root.to_path_buf(),
        _ => here(),
    }
}

/// Why the repo at `root` can't have the `checks_after_review` of `cfg`, or its
/// `script_tests_before_pr`; `None` when it can.
pub fn after_review_problem(root: &Path, cfg: &VerifyConfig) -> Option<String> {
    let file = if cfg.config_file.is_empty() {
        VERIFY_CONFIG_PATH
    } else {
        cfg.config_file.as_str()
    };
    if cfg.after_review != AfterReview::Quick {
        if cfg.script_tests_before_pr == ScriptTestsBeforePr::Near {
            return Some(format!(
                "{file}: script_tests_before_pr = \"near\" needs checks_after_review = \"quick\": \
                 the script tests it leaves to CI are covered only when the run waits for CI \
                 before it ends as approved"
            ));
        }
        return None;
    }
    let why = match read_pipeline_toml(root) {
        Err(e) => format!("whether CI runs on the repo's PRs can't be read: {e}"),
        Ok(Some(p)) if p.ci.as_ref().is_some_and(|ci| !ci.runs_on_prs) => {
            "pipeline.toml says `[ci] runs_on_prs = false`: no CI runs on the repo's PRs"
                .to_string()
        }
        Ok(_) => {
            let (found, unread) = scan_ran_steps(root);
            if found {
                return None;
            }
            let mut why = format!(
                "no workflow in {WORKFLOWS} has a step named `{RAN}<check>`, so CI doesn't say \
                 what it ran"
            );
            if !unread.is_empty() {
                why.push_str(&format!(
                    " (could not read or parse: {})",
                    unread.join("; ")
                ));
            }
            why
        }
    };
    Some(format!(
        "{file}: checks_after_review = \"quick\" leaves the full tests to CI, but {why}"
    ))
}

/// Whether a workflow of the checkout has a `ran: <check>` step, and what went wrong reading the
/// ones that couldn't be read or parsed (`<file>: <error>`). A folder that isn't there has none.
fn scan_ran_steps(root: &Path) -> (bool, Vec<String>) {
    let dir = root.join(WORKFLOWS);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (false, Vec::new()),
        Err(e) => return (false, vec![format!("{WORKFLOWS}: {e}")]),
    };
    let mut unread = Vec::new();
    let mut found = false;
    for path in entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "yml" || x == "yaml"))
    {
        let name = path
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        match std::fs::read_to_string(&path) {
            Err(e) => unread.push(format!("{WORKFLOWS}/{name}: {e}")),
            Ok(text) => match names_a_ran_step(&text) {
                Ok(true) => found = true,
                Ok(false) => {}
                Err(e) => unread.push(format!("{WORKFLOWS}/{name}: {e}")),
            },
        }
    }
    (found, unread)
}

fn names_a_ran_step(yaml: &str) -> Result<bool, serde_yml::Error> {
    let workflow = serde_yml::from_str::<Value>(yaml)?;
    let Some(jobs) = workflow.get("jobs").and_then(Value::as_mapping) else {
        return Ok(false);
    };
    Ok(jobs
        .iter()
        .filter_map(|(_, job)| job.get("steps").and_then(Value::as_sequence))
        .flatten()
        .filter_map(|step| step.get("name").and_then(Value::as_str))
        .any(|name| {
            name.strip_prefix(RAN)
                .is_some_and(|check| !check.trim().is_empty())
        }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::parse_verify_config;
    use crate::test_helpers::write_fixture;

    const CI: &str = "on: pull_request\njobs:\n  fmt:\n    steps:\n      - run: cargo fmt --check\n      - name: \"ran: cargo fmt\"\n        run: echo ran\n";

    fn problem(config: &str, files: &[(&str, &str)]) -> Option<String> {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in files {
            write_fixture(dir.path(), path, text);
        }
        let cfg = parse_verify_config(config, VERIFY_CONFIG_PATH).unwrap();
        after_review_problem(dir.path(), &cfg)
    }

    const QUICK: &str = "after_review = \"quick\"";

    #[test]
    fn quick_needs_a_workflow_that_says_what_it_ran() {
        assert_eq!(problem(QUICK, &[(".github/workflows/ci.yml", CI)]), None);
        assert_eq!(problem(QUICK, &[(".github/workflows/x.yaml", CI)]), None);
        let commented = CI.replace(
            "- name: \"ran: cargo fmt\"",
            "- name: fmt # \"ran: cargo fmt\"",
        );
        let cases: [&[(&str, &str)]; 5] = [
            &[],
            &[(".github/workflows/ci.yml", commented.as_str())],
            &[(".github/workflows/ci.yml", "jobs: [\n  \"ran: x\"")],
            &[(".github/workflows/README.md", CI)],
            &[(
                ".github/workflows/ci.yml",
                "jobs:\n  a:\n    name: \"ran: x\"\n    uses: ./b.yml\n",
            )],
        ];
        for files in cases {
            let p = problem(QUICK, files).unwrap_or_else(|| panic!("{files:?} was accepted"));
            assert!(
                p.starts_with(".conductor/verify.toml: checks_after_review"),
                "{p}"
            );
            assert!(p.contains("no workflow in .github/workflows"), "{p}");
        }
    }

    #[test]
    fn a_workflow_that_does_not_parse_is_named_in_the_refusal() {
        let p = problem(
            QUICK,
            &[(".github/workflows/bad.yml", "jobs: [\n  \"ran: x\"")],
        )
        .unwrap();
        assert!(p.contains("no workflow in .github/workflows"), "{p}");
        assert!(
            p.contains("could not read or parse: .github/workflows/bad.yml: "),
            "{p}"
        );
        let p = problem(QUICK, &[]).unwrap();
        assert!(!p.contains("could not read or parse"), "{p}");
    }

    #[test]
    fn quick_needs_ci_on_the_prs() {
        let with = |toml: &'static str| {
            problem(
                QUICK,
                &[
                    (".github/workflows/ci.yml", CI),
                    (".conductor/pipeline.toml", toml),
                ],
            )
        };
        for toml in ["[ci]\nruns_on_prs = false\n", "[ci]\npr_checks = false\n"] {
            let p = with(toml).unwrap();
            assert!(p.contains("`[ci] runs_on_prs = false`"), "{toml}: {p}");
        }
        assert_eq!(with("[ci]\npr_checks = true\n"), None);
        assert_eq!(with("[ci]\nruns_on_prs = true\n"), None);
        assert!(with("[ci]\npr_checks = 3\n")
            .unwrap()
            .contains("can't be read"));
    }

    #[test]
    fn checks_after_review_and_after_review_ask_the_same() {
        for key in ["checks_after_review", "after_review"] {
            let quick = format!("{key} = \"quick\"");
            assert!(problem(&quick, &[]).is_some(), "{key}");
            assert_eq!(
                problem(&quick, &[(".github/workflows/ci.yml", CI)]),
                None,
                "{key}"
            );
            assert_eq!(problem(&format!("{key} = \"full\""), &[]), None, "{key}");
        }
    }

    #[test]
    fn near_needs_quick() {
        let ci = [(".github/workflows/ci.yml", CI)];
        for config in [
            "script_tests_before_pr = \"near\"",
            "script_tests_before_pr = \"near\"\nchecks_after_review = \"full\"",
            "script_tests_before_pr = \"near\"\nafter_review = \"full\"",
        ] {
            let p = problem(config, &ci).unwrap_or_else(|| panic!("{config} was accepted"));
            assert!(
                p.starts_with(
                    ".conductor/verify.toml: script_tests_before_pr = \"near\" needs \
                     checks_after_review = \"quick\""
                ),
                "{p}"
            );
        }
        let near_quick = "script_tests_before_pr = \"near\"\nchecks_after_review = \"quick\"";
        assert_eq!(problem(near_quick, &ci), None);
        // With quick, quick's own rule still applies.
        let p = problem(near_quick, &[]).unwrap();
        assert!(p.contains("no workflow in .github/workflows"), "{p}");
        for config in ["script_tests_before_pr = \"affected\"", ""] {
            assert_eq!(problem(config, &[]), None, "{config}");
        }
    }

    #[test]
    fn full_needs_nothing() {
        for config in [
            "",
            "after_review = \"full\"",
            "checks_after_review = \"full\"",
        ] {
            let files = [(".conductor/pipeline.toml", "[ci]\npr_checks = false\n")];
            assert_eq!(problem(config, &files), None);
        }
    }

    #[test]
    fn the_root_is_the_folder_that_holds_the_conductor_folder() {
        for (path, root) in [
            (".conductor/verify.toml", "."),
            ("/r/.conductor/verify.toml", "/r"),
            ("a/b/.conductor/verify.toml", "a/b"),
            ("/tmp/verify.toml", "."),
        ] {
            assert_eq!(repo_root_of(Path::new(path)), Path::new(root), "{path}");
        }
    }

    /// conductor-ai's own file asks bump.sh to turn a setting on, or to rename one (#4605), in a
    /// release commit. With the lines changed as bump.sh changes them, the file must still pass
    /// the whole config check.
    #[test]
    fn conductor_ais_file_with_the_line_turned_on_passes() {
        let root = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/.."));
        let text = std::fs::read_to_string(root.join(VERIFY_CONFIG_PATH)).unwrap();
        let mut on: Vec<&str> = Vec::new();
        let mut lines = text.lines();
        while let Some(l) = lines.next() {
            let setting = |prefix: &str| {
                l.strip_prefix(prefix)
                    .and_then(|rest| rest.split_once(" release: "))
                    .map(|(_, setting)| setting)
            };
            if let Some(setting) = setting("# Rename it with the ") {
                // The marker and the old line after it become the setting.
                lines.next().expect("a line after the rename marker");
                on.push(setting);
            } else {
                on.push(setting("# Turn it on with the ").unwrap_or(l));
            }
        }
        let cfg = parse_verify_config(&on.join("\n"), VERIFY_CONFIG_PATH).unwrap();
        assert_eq!(cfg.after_review, AfterReview::Quick);
        assert_eq!(after_review_problem(root, &cfg), None);
    }
}
