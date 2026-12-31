//! The suites an earlier step of the same run passed (#4410): `--passed-suites`.
//!
//! merge-prepared's `merged-base-suites` (merged-suites.sh) runs the matching `[[test_when]]`
//! suites on the merged head and emits `suites_passed_record`, the JSON object
//! [`PassedSuites`]. verify.sh passes it on to `conductor pipeline verify --passed-suites`, and
//! a matched `[[test_when]]` entry named there is recorded as a pass, `passed in <step> on
//! <sha7>`, without running again.
//!
//! It counts only when every rule holds ([`PassedSuites::applies`]): its `head` is exactly the
//! commit verify tests, verify's tree is clean, and its `run` is the non-empty id of the run
//! verify itself belongs to (`CONDUCTOR_WORKFLOW_RUN_ID`). Anything else skips nothing.

use std::collections::BTreeMap;

use serde::Deserialize;

/// What merged-suites.sh emits as `suites_passed_record`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct PassedSuites {
    /// The workflow run of the step that ran the suites.
    pub run: String,
    /// The step that ran them (`merged-base-suites`).
    #[serde(default)]
    pub step: String,
    /// The full commit they passed on, with a clean tree.
    pub head: String,
    /// The names of the `[[test_when]]` entries that passed.
    pub suites: Vec<String>,
}

/// The suites to record as passed, name → summary, or why none is.
pub type PassedNotes = BTreeMap<String, String>;

impl PassedSuites {
    /// Read `raw`, the value of `--passed-suites`.
    pub fn parse(raw: &str) -> Result<PassedSuites, String> {
        serde_json::from_str(raw).map_err(|e| format!("--passed-suites is not readable: {e}"))
    }

    /// The summary of each listed suite (`passed in <step> on <sha7>`) when the record applies
    /// to a verify of `tested_sha` (`clean`: its tracked files were clean) in run `run_id`;
    /// else the reason it doesn't.
    pub fn applies(
        &self,
        tested_sha: &str,
        clean: bool,
        run_id: Option<&str>,
    ) -> Result<PassedNotes, String> {
        if self.head.is_empty() || tested_sha.is_empty() || self.head != tested_sha {
            return Err(format!(
                "they passed on {}, not on the commit verify tests ({})",
                short(&self.head),
                short(tested_sha)
            ));
        }
        if !clean {
            return Err("the working tree has uncommitted changes".to_string());
        }
        let own = run_id.unwrap_or_default();
        if self.run.is_empty() || own.is_empty() || self.run != own {
            return Err(format!(
                "they passed in run '{}', not in verify's own run '{own}'",
                self.run
            ));
        }
        let step = if self.step.is_empty() {
            "an earlier step"
        } else {
            self.step.as_str()
        };
        let note = format!("passed in {step} on {}", short(&self.head));
        Ok(self
            .suites
            .iter()
            .filter(|s| !s.is_empty())
            .map(|s| (s.clone(), note.clone()))
            .collect())
    }
}

/// Resolve `--passed-suites` for a verify of `tested_sha`: the notes to use, or `None` and the
/// warning to print. An empty or unfilled (`{{…}}`) value is nothing, with no warning.
pub fn resolve(
    raw: Option<&str>,
    tested_sha: &str,
    clean: bool,
    run_id: Option<&str>,
) -> (Option<PassedNotes>, Option<String>) {
    let raw = match raw.map(str::trim) {
        None | Some("") => return (None, None),
        Some(r) if r.contains("{{") => return (None, None),
        Some(r) => r,
    };
    match PassedSuites::parse(raw).and_then(|p| p.applies(tested_sha, clean, run_id)) {
        Ok(notes) => (Some(notes), None),
        Err(why) => (
            None,
            Some(format!(
                "--passed-suites not used, every matched [[test_when]] suite runs: {why}"
            )),
        ),
    }
}

/// The first 7 characters of `sha`, as the summaries name a commit.
pub(super) fn short(sha: &str) -> String {
    if sha.is_empty() {
        "no commit".to_string()
    } else {
        sha.chars().take(7).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn record() -> PassedSuites {
        PassedSuites {
            run: "run-1".to_string(),
            step: "merged-base-suites".to_string(),
            head: SHA.to_string(),
            suites: vec!["ui-suite".to_string()],
        }
    }

    #[test]
    fn applies_on_the_same_clean_head_in_the_same_run() {
        let notes = record().applies(SHA, true, Some("run-1")).unwrap();
        assert_eq!(
            notes.get("ui-suite").map(String::as_str),
            Some("passed in merged-base-suites on 0123456")
        );
        assert_eq!(notes.len(), 1);
    }

    #[test]
    fn another_head_skips_nothing() {
        let other = "fedcba9876543210fedcba9876543210fedcba98";
        assert!(record().applies(other, true, Some("run-1")).is_err());
        assert!(record().applies("", true, Some("run-1")).is_err());
        // A short sha is not the same head.
        assert!(record().applies(&SHA[..7], true, Some("run-1")).is_err());
        let mut no_head = record();
        no_head.head = String::new();
        assert!(no_head.applies(SHA, true, Some("run-1")).is_err());
    }

    #[test]
    fn a_dirty_tree_skips_nothing() {
        let err = record().applies(SHA, false, Some("run-1")).unwrap_err();
        assert!(err.contains("uncommitted"), "{err}");
    }

    #[test]
    fn another_or_no_run_skips_nothing() {
        assert!(record().applies(SHA, true, Some("run-2")).is_err());
        assert!(record().applies(SHA, true, None).is_err());
        assert!(record().applies(SHA, true, Some("")).is_err());
        let mut no_run = record();
        no_run.run = String::new();
        assert!(no_run.applies(SHA, true, Some("")).is_err());
        assert!(no_run.applies(SHA, true, None).is_err());
    }

    #[test]
    fn an_empty_step_names_an_earlier_step() {
        let mut r = record();
        r.step = String::new();
        let notes = r.applies(SHA, true, Some("run-1")).unwrap();
        assert_eq!(notes["ui-suite"], "passed in an earlier step on 0123456");
    }

    #[test]
    fn unreadable_json_skips_nothing_with_a_warning() {
        for raw in ["not json", "{}", r#"{"run":"run-1","head":"x"}"#, "[]"] {
            let (notes, warning) = resolve(Some(raw), SHA, true, Some("run-1"));
            assert!(notes.is_none(), "{raw}");
            assert!(warning.is_some(), "{raw}");
        }
    }

    #[test]
    fn an_empty_or_unfilled_value_is_nothing_without_a_warning() {
        for raw in [None, Some(""), Some("  "), Some("{{suites_passed_record}}")] {
            assert_eq!(resolve(raw, SHA, true, Some("run-1")), (None, None));
        }
    }

    #[test]
    fn resolve_reads_a_record_that_applies() {
        let raw = format!(
            r#"{{"run":"run-1","step":"merged-base-suites","head":"{SHA}","suites":["ui-suite","api"]}}"#
        );
        let (notes, warning) = resolve(Some(&raw), SHA, true, Some("run-1"));
        assert!(warning.is_none());
        let notes = notes.unwrap();
        assert_eq!(
            notes.keys().cloned().collect::<Vec<_>>(),
            vec!["api", "ui-suite"]
        );
        let (notes, warning) = resolve(Some(&raw), SHA, true, Some("run-9"));
        assert!(notes.is_none());
        assert!(warning.unwrap().contains("run-9"));
    }
}
