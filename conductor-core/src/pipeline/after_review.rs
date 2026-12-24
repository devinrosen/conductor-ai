//! Whether a repo may set `after_review = "quick"` in verify.toml (#4367).
//!
//! The setting leaves the full tests after a review fix and after a base merge to CI. That is
//! only safe where CI runs on the repo's PRs and says what it ran, with a step named
//! `ran: <check>` (#4364). Both are read from the checkout's files, without a call to GitHub.
//! The parser of verify.toml sees only that file's text, so the rule is here. `conductor
//! pipeline verify-config`, `conductor pipeline quick-check` and `conductor workflow validate`
//! apply it.

use std::path::{Path, PathBuf};

use serde_yml::Value;

use super::pin::read_pipeline_toml;
use super::verify_config::{AfterReview, VerifyConfig, VERIFY_CONFIG_PATH};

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

/// Why the repo at `root` can't have the `after_review` of `cfg`; `None` when it can.
pub fn after_review_problem(root: &Path, cfg: &VerifyConfig) -> Option<String> {
    if cfg.after_review != AfterReview::Quick {
        return None;
    }
    let why = match read_pipeline_toml(root) {
        Err(e) => format!("whether CI runs on the repo's PRs can't be read: {e}"),
        Ok(Some(p)) if p.ci.as_ref().is_some_and(|ci| !ci.pr_checks) => {
            "pipeline.toml says `[ci] pr_checks = false`: no CI runs on the repo's PRs".to_string()
        }
        Ok(_) if !has_ran_step(root) => format!(
            "no workflow in {WORKFLOWS} has a step named `{RAN}<check>`, so CI doesn't say what \
             it ran"
        ),
        Ok(_) => return None,
    };
    let file = if cfg.config_file.is_empty() {
        VERIFY_CONFIG_PATH
    } else {
        cfg.config_file.as_str()
    };
    Some(format!(
        "{file}: after_review = \"quick\" leaves the full tests to CI, but {why}"
    ))
}

/// Whether a workflow of the checkout has a `ran: <check>` step. A file that can't be read or
/// parsed counts as having none.
fn has_ran_step(root: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(root.join(WORKFLOWS)) else {
        return false;
    };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "yml" || x == "yaml"))
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .any(|text| names_a_ran_step(&text))
}

fn names_a_ran_step(yaml: &str) -> bool {
    let Ok(workflow) = serde_yml::from_str::<Value>(yaml) else {
        return false;
    };
    let Some(jobs) = workflow.get("jobs").and_then(Value::as_mapping) else {
        return false;
    };
    jobs.iter()
        .filter_map(|(_, job)| job.get("steps").and_then(Value::as_sequence))
        .flatten()
        .filter_map(|step| step.get("name").and_then(Value::as_str))
        .any(|name| {
            name.strip_prefix(RAN)
                .is_some_and(|check| !check.trim().is_empty())
        })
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
            assert!(p.starts_with(".conductor/verify.toml: after_review"), "{p}");
            assert!(p.contains("no workflow in .github/workflows"), "{p}");
        }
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
        let p = with("[ci]\npr_checks = false\n").unwrap();
        assert!(p.contains("pr_checks = false"), "{p}");
        assert_eq!(with("[ci]\npr_checks = true\n"), None);
        assert!(with("[ci]\npr_checks = 3\n")
            .unwrap()
            .contains("can't be read"));
    }

    #[test]
    fn full_needs_nothing() {
        for config in ["", "after_review = \"full\""] {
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

    /// conductor-ai's own file asks bump.sh to turn the setting on in a release commit. With the
    /// line turned on, as bump.sh does it, the file must still pass the whole config check.
    #[test]
    fn conductor_ais_file_with_the_line_turned_on_passes() {
        let root = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/.."));
        let text = std::fs::read_to_string(root.join(VERIFY_CONFIG_PATH)).unwrap();
        let on: Vec<&str> = text
            .lines()
            .map(|l| {
                l.strip_prefix("# Turn it on with the ")
                    .and_then(|rest| rest.split_once(" release: "))
                    .map_or(l, |(_, setting)| setting)
            })
            .collect();
        let cfg = parse_verify_config(&on.join("\n"), VERIFY_CONFIG_PATH).unwrap();
        assert_eq!(cfg.after_review, AfterReview::Quick);
        assert_eq!(after_review_problem(root, &cfg), None);
    }
}
