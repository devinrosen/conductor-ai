//! The checks that ran and passed on a commit, kept for the later steps on the same commit
//! (#4706): `<git dir>/conductor-verify/<sha>/checks.json`, beside the stage records
//! ([`super::store`]).
//!
//! `conductor pipeline acceptance-checks` writes and reads it, whatever its step is called. A
//! pass counts for a later step only with the same scope and the same deciding files
//! ([`super::memo::deciders`]), and the file's place says the rest: exactly this commit, in this
//! worktree. An entry always names the step and the run that did the work, so a result that was
//! itself reused, or that came from CI, is never written, and without a step and a run ID nothing
//! is.
//!
//! A record that can't be read, or that has another `version` or another `head`, counts as
//! empty: the checks run, and the next pass writes a new one.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::store::Store;

/// The `version` this build writes, and the only one it reads.
pub(super) const VERSION: u32 = 1;

/// The record of one commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptChecks {
    pub version: u32,
    pub head: String,
    /// Check name → its last pass.
    pub checks: BTreeMap<String, KeptCheck>,
}

/// One check that ran and passed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptCheck {
    pub summary: String,
    /// The step it ran in.
    pub step: String,
    /// The workflow run of that step.
    pub run_id: String,
    /// When its stage was finished, in UTC.
    pub passed_at: String,
    /// What it covered ([`super::gate::scope_of`]).
    pub scope: String,
    /// The hash of what decided it ([`super::memo::deciders`]).
    pub deciders: String,
}

impl KeptChecks {
    /// A record of `head` without a check.
    pub fn empty(head: &str) -> KeptChecks {
        KeptChecks {
            version: VERSION,
            head: head.to_string(),
            checks: BTreeMap::new(),
        }
    }

    /// The record `json` holds, when it is one of `head` in this build's version.
    pub fn parse(json: &str, head: &str) -> Option<KeptChecks> {
        serde_json::from_str::<KeptChecks>(json)
            .ok()
            .filter(|k| k.version == VERSION && k.head == head)
    }
}

/// The step and the run that the checks run in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RanIn {
    pub step: String,
    pub run_id: String,
}

/// A check that passed in the stage just finished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Passed {
    pub name: String,
    pub summary: String,
    pub scope: String,
}

/// The record of the commit under test, as one run reads and writes it.
#[derive(Debug)]
pub(super) struct Keeper {
    store: Store,
    record: KeptChecks,
    deciders: String,
    /// `None` for a run by hand: it reads the record and adds no pass to it.
    ran_in: Option<RanIn>,
}

impl Keeper {
    pub(super) fn open(
        store: Store,
        head: &str,
        deciders: String,
        ran_in: Option<RanIn>,
    ) -> Keeper {
        Keeper {
            record: store.read_checks(head),
            store,
            deciders,
            ran_in,
        }
    }

    /// The commit the record is for.
    pub(super) fn head(&self) -> &str {
        &self.record.head
    }

    /// The kept pass of check `name` with exactly this `scope` and the current deciding files.
    pub(super) fn find(&self, name: &str, scope: &str) -> Option<&KeptCheck> {
        self.record
            .checks
            .get(name)
            .filter(|k| k.scope == scope && k.deciders == self.deciders)
    }

    /// Keep `passed` and forget `failed`, and write the record when that changes it.
    pub(super) fn settle(&mut self, passed: Vec<Passed>, failed: &[String]) -> Result<(), String> {
        let mut changed = false;
        for name in failed {
            changed |= self.record.checks.remove(name).is_some();
        }
        if let Some(by) = &self.ran_in {
            let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            for p in passed {
                changed = true;
                self.record.checks.insert(
                    p.name,
                    KeptCheck {
                        summary: p.summary,
                        step: by.step.clone(),
                        run_id: by.run_id.clone(),
                        passed_at: now.clone(),
                        scope: p.scope,
                        deciders: self.deciders.clone(),
                    },
                );
            }
        }
        if !changed {
            return Ok(());
        }
        self.store.write_checks(&self.record)
    }
}

#[cfg(test)]
mod tests {
    use super::super::store::KEEP;
    use super::*;

    fn passed(name: &str) -> Vec<Passed> {
        vec![Passed {
            name: name.to_string(),
            summary: "ok".to_string(),
            scope: "s".to_string(),
        }]
    }

    fn keeper(store: &Store, head: &str, deciders: &str) -> Keeper {
        let by = RanIn {
            step: "approval-checks".to_string(),
            run_id: "01RUN".to_string(),
        };
        Keeper::open(store.clone(), head, deciders.to_string(), Some(by))
    }

    #[test]
    fn a_kept_pass_is_found_again_with_the_same_scope_and_deciders_only() {
        let d = tempfile::tempdir().unwrap();
        let st = Store::at(d.path().to_path_buf());
        keeper(&st, "c0", "d").settle(passed("fmt"), &[]).unwrap();
        let k = keeper(&st, "c0", "d");
        let found = k.find("fmt", "s").expect("the pass");
        assert_eq!(
            (found.step.as_str(), found.run_id.as_str()),
            ("approval-checks", "01RUN")
        );
        assert!(found.passed_at.ends_with('Z'), "{}", found.passed_at);
        assert!(k.find("fmt", "wider").is_none());
        assert!(k.find("clippy", "s").is_none());
        assert!(keeper(&st, "c0", "other").find("fmt", "s").is_none());
        assert!(keeper(&st, "c1", "d").find("fmt", "s").is_none());
    }

    #[test]
    fn a_failure_removes_only_its_own_entry() {
        let d = tempfile::tempdir().unwrap();
        let st = Store::at(d.path().to_path_buf());
        let mut k = keeper(&st, "c0", "d");
        k.settle(passed("fmt"), &[]).unwrap();
        k.settle(passed("clippy"), &["fmt".to_string()]).unwrap();
        let k = keeper(&st, "c0", "d");
        assert!(k.find("fmt", "s").is_none());
        assert!(k.find("clippy", "s").is_some());
    }

    #[test]
    fn a_record_that_isnt_this_builds_or_this_commits_counts_as_empty() {
        let mut k = KeptChecks::empty("c0");
        assert_eq!(
            KeptChecks::parse(&serde_json::to_string(&k).unwrap(), "c0"),
            Some(k.clone())
        );
        assert_eq!(
            KeptChecks::parse(&serde_json::to_string(&k).unwrap(), "c1"),
            None
        );
        k.version = VERSION + 1;
        assert_eq!(
            KeptChecks::parse(&serde_json::to_string(&k).unwrap(), "c0"),
            None
        );
        assert_eq!(KeptChecks::parse("{\"version\": 1", "c0"), None);
    }

    #[test]
    fn the_record_is_pruned_with_the_stage_records() {
        let d = tempfile::tempdir().unwrap();
        let st = Store::at(d.path().join("records"));
        for i in 0..KEEP + 3 {
            keeper(&st, &format!("c{i}"), "d")
                .settle(passed("fmt"), &[])
                .unwrap();
        }
        let dirs = std::fs::read_dir(d.path().join("records")).unwrap().count();
        assert!(dirs <= KEEP, "{dirs} commits kept");
        let newest = format!("c{}", KEEP + 2);
        assert!(keeper(&st, &newest, "d").find("fmt", "s").is_some());
    }
}
