//! The settings of `.conductor/pipeline.toml` and `.conductor/verify.toml` that have a new name
//! (#4605), and the one place the Rust code learns an old name from.
//!
//! An old name means what its new name means, and it keeps working, with no date for its
//! removal. Each parser reads it through [`RENAMES`]:
//!
//! - `pipeline.toml` (`conductor_core::pipeline::pin::parse_pipeline_toml`) runs [`check`] on the
//!   file first, which refuses an old and a new name of the same setting together; its typed parse
//!   reads the old name as a serde `alias` of the new field, and a test holds every alias to this
//!   table.
//! - `verify.toml` ([`super::verify_config`]) matches only the new names: it looks each key up
//!   with [`find`] and turns an old key, and the old values of a renamed value, into the new.
//!
//! `conductor pipeline drift` and `conductor workflow validate` list the old names a repo uses
//! ([`old_names_in`]). A run doesn't warn about them.
//!
//! The base's scripts have their own copy of the keys they read, in
//! `.conductor/scripts/lib-setting-names.sh`.
//!
//! `[queue.agent] fix_attempts` and `fix_hours` (#4629) are two parts of one new setting,
//! `fixes = { attempts, longest }`: both entries have the new name `fixes`, and
//! `conductor_core::queue::watch::modes::read_old_fix_keys` turns them into it together, a 0 in
//! either being `"none"`. config.toml's `[queue.watch_modes.<name>]` reads them the same way.
//!
//! Part 2 of #4499 (#4606, one way to write a duration) renames `[flaky] budget_secs`, a number
//! of seconds, to `[flaky] budget`, a duration string; `values` stays empty, because the type of
//! the value changes and the parser reads each name in its own form. A bare number in `timeout`
//! still means seconds: it is no old name, so it isn't listed.

use std::path::Path;

use serde::{Deserialize, Serialize};

use conductor_base::watch_modes::OLD_FIX_KEYS;

/// Path of the pin file relative to a repo root.
pub const PIN_FILE: &str = ".conductor/pipeline.toml";

/// The file a setting is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsFile {
    /// `.conductor/pipeline.toml`.
    Pipeline,
    /// `.conductor/verify.toml`.
    Verify,
}

impl SettingsFile {
    /// The file's path relative to a repo root.
    pub fn path(self) -> &'static str {
        match self {
            SettingsFile::Pipeline => PIN_FILE,
            SettingsFile::Verify => ".conductor/verify.toml",
        }
    }
}

/// One renamed setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rename {
    pub file: SettingsFile,
    /// The tables the key is in, outermost first: empty for the root table.
    pub table: &'static [&'static str],
    /// The last table of `table` is an array of tables, a list of rules: `[[queue.hold_merge]]`.
    pub rules: bool,
    /// The key is a table of its own: `[resources]`.
    pub is_table: bool,
    pub old: &'static str,
    pub new: &'static str,
    /// The values that changed with the key, `(old value, new value)`. Empty when the values
    /// stay the same. The old key takes only the old values and the new key only the new ones.
    pub values: &'static [(&'static str, &'static str)],
    /// The old name is one part of the new setting, which holds more: a whole number of 0 or
    /// more, where 0 means `"none"`. Several old names share the new one (#4629: `fix_attempts`
    /// and `fix_hours` are `fixes`), and the parser turns them into it together.
    pub part: bool,
}

/// Every renamed setting.
pub const RENAMES: &[Rename] = &[
    Rename {
        file: SettingsFile::Pipeline,
        table: &["ci"],
        rules: false,
        is_table: false,
        old: "pr_checks",
        new: "runs_on_prs",
        values: &[],
        part: false,
    },
    Rename {
        file: SettingsFile::Pipeline,
        table: &[],
        rules: false,
        is_table: true,
        old: "resources",
        new: "step_pools",
        values: &[],
        part: false,
    },
    Rename {
        file: SettingsFile::Pipeline,
        table: &["queue", "hold_merge"],
        rules: true,
        is_table: false,
        old: "base",
        new: "base_branch",
        values: &[],
        part: false,
    },
    Rename {
        file: SettingsFile::Pipeline,
        table: &["queue", "finish_on_approve"],
        rules: true,
        is_table: false,
        old: "base",
        new: "base_branch",
        values: &[],
        part: false,
    },
    Rename {
        file: SettingsFile::Pipeline,
        table: &["queue", "agent"],
        rules: false,
        is_table: false,
        old: OLD_FIX_KEYS[0],
        new: "fixes",
        values: &[],
        part: true,
    },
    Rename {
        file: SettingsFile::Pipeline,
        table: &["queue", "agent"],
        rules: false,
        is_table: false,
        old: OLD_FIX_KEYS[1],
        new: "fixes",
        values: &[],
        part: true,
    },
    Rename {
        file: SettingsFile::Verify,
        table: &[],
        rules: false,
        is_table: false,
        old: "after_review",
        new: "checks_after_review",
        values: &[],
        part: false,
    },
    Rename {
        file: SettingsFile::Verify,
        table: &["review"],
        rules: false,
        is_table: false,
        old: "code",
        new: "files_are_code",
        values: &[("listed", "if-listed"), ("all-except", "unless-listed")],
        part: false,
    },
    Rename {
        file: SettingsFile::Verify,
        table: &["review"],
        rules: false,
        is_table: false,
        old: "detect_diff",
        new: "pick_reviewers_from",
        values: &[("full", "full-diff"), ("scope", "review-scope")],
        part: false,
    },
    Rename {
        file: SettingsFile::Verify,
        table: &["flaky"],
        rules: false,
        is_table: false,
        old: "budget_secs",
        new: "budget",
        values: &[],
        part: false,
    },
];

/// An old name a file uses, with its new name, for `pipeline drift` and `workflow validate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OldSettingName {
    /// The file, relative to the repo root: `.conductor/pipeline.toml`.
    pub file: String,
    /// The old name as the file has it: `` `[ci] pr_checks` ``.
    pub old: String,
    /// What to write instead: `` `[ci] runs_on_prs` ``.
    pub new: String,
}

impl Rename {
    /// The setting named with `key`, in backticks, with `value` when the value changed with the
    /// key: `` `[ci] pr_checks` ``, `` `[resources]` ``, `` `base` in `[[queue.hold_merge]]` ``,
    /// `` `[review] code = "all-except"` ``.
    fn name_with(&self, key: &str, value: Option<&str>) -> String {
        let value = match value {
            Some(v) if !self.values.is_empty() => format!(" = \"{v}\""),
            _ => String::new(),
        };
        let table = self.table.join(".");
        if self.rules {
            format!("`{key}{value}` in `[[{table}]]`")
        } else if self.is_table {
            format!("`[{key}]`")
        } else if table.is_empty() {
            format!("`{key}{value}`")
        } else {
            format!("`[{table}] {key}{value}`")
        }
    }

    /// The old name, in backticks, with `old_value` when the value changed with the key.
    pub fn old_name(&self, old_value: Option<&str>) -> String {
        self.name_with(self.old, old_value)
    }

    /// The new name, in backticks, with the new value of `old_value`.
    pub fn new_name(&self, old_value: Option<&str>) -> String {
        self.name_with(self.new, old_value.map(|v| self.new_value(v).unwrap_or(v)))
    }

    /// The new value of an old one: `all-except` → `unless-listed`. `None` for a value the old
    /// key doesn't take. The value itself when the values didn't change.
    pub fn new_value<'v>(&self, old_value: &'v str) -> Option<&'v str> {
        if self.values.is_empty() {
            return Some(old_value);
        }
        self.values
            .iter()
            .find(|(old, _)| *old == old_value)
            .map(|(_, new)| *new)
    }

    /// The old value of a new one, which the parser stores (`unless-listed` → `all-except`), so
    /// that what `verify-config` prints stays the same for an older pipeline base. `None` for a
    /// value the new key doesn't take. The value itself when the values didn't change.
    pub fn old_value<'v>(&self, new_value: &'v str) -> Option<&'v str> {
        if self.values.is_empty() {
            return Some(new_value);
        }
        self.values
            .iter()
            .find(|(_, new)| *new == new_value)
            .map(|(old, _)| *old)
    }

    /// Whether the key, under its old name when `old_key`, takes the value `v`. Any value when
    /// the values didn't change.
    pub fn takes(&self, old_key: bool, v: &str) -> bool {
        self.values.is_empty()
            || self
                .values
                .iter()
                .any(|(old, new)| v == if old_key { *old } else { *new })
    }

    /// The value a parser stores for `v`, written under the old name when `old_key`: the old
    /// value, which a new one is turned into.
    pub fn stored_value<'v>(&self, old_key: bool, v: &'v str) -> &'v str {
        if old_key {
            v
        } else {
            self.old_value(v).unwrap_or(v)
        }
    }

    /// The values a key takes, quoted and joined with "or": `"if-listed" or "unless-listed"`.
    pub fn values_of(&self, old_key: bool) -> String {
        let quoted: Vec<String> = self
            .values
            .iter()
            .map(|(old, new)| format!("\"{}\"", if old_key { old } else { new }))
            .collect();
        quoted.join(" or ")
    }

    /// The error for a file that has both names: they are one setting, and the old one goes.
    /// `rule` is the number of the rule in a list of rules.
    pub fn both_names_message(&self, rule: Option<usize>) -> String {
        let at = match rule {
            Some(n) => format!("`[[{}]]` rule {n}: ", self.table.join(".")),
            None => String::new(),
        };
        let (old, new) = if self.rules {
            (format!("`{}`", self.old), format!("`{}`", self.new))
        } else {
            (self.old_name(None), self.new_name(None))
        };
        format!(
            "{at}{old} and {new} are the same setting, under its old and its new name; keep only \
             {new}"
        )
    }
}

/// The renamed setting of `file` that `key` names, in the table `table`, under its old or its
/// new name, and whether `key` is the old name. A new name that several old ones share (a
/// [`Rename::part`]) gives the first of them.
pub fn find(file: SettingsFile, table: &[&str], key: &str) -> Option<(&'static Rename, bool)> {
    RENAMES
        .iter()
        .filter(|r| r.file == file && r.table == table)
        .find_map(|r| {
            if r.old == key {
                Some((r, true))
            } else if r.new == key {
                Some((r, false))
            } else {
                None
            }
        })
}

/// The current name of `key` in `table` of `file`: its new name when it is an old one, else
/// `key`.
pub fn current<'k>(file: SettingsFile, table: &[&str], key: &'k str) -> &'k str {
    match find(file, table, key) {
        Some((r, true)) => r.new,
        _ => key,
    }
}

/// The old names `raw`, a whole `file`, uses, and the first setting it has under both names.
fn walk(file: SettingsFile, raw: &toml::Value) -> (Vec<OldSettingName>, Option<String>) {
    let mut found = Vec::new();
    let mut both = None;
    for r in RENAMES.iter().filter(|r| r.file == file) {
        let Some(outer) = r.table.iter().try_fold(raw, |v, t| v.get(*t)) else {
            continue;
        };
        let tables: Vec<(Option<usize>, &toml::Value)> = match (r.rules, outer) {
            (true, toml::Value::Array(items)) => items
                .iter()
                .enumerate()
                .map(|(i, v)| (Some(i + 1), v))
                .collect(),
            (true, _) => continue,
            (false, v) => vec![(None, v)],
        };
        for (rule, table) in tables {
            let Some(table) = table.as_table() else {
                continue;
            };
            let old = table.get(r.old);
            if old.is_some() && table.contains_key(r.new) {
                both.get_or_insert_with(|| r.both_names_message(rule));
            }
            if let Some(value) = old {
                let entry = OldSettingName {
                    file: file.path().to_string(),
                    old: r.old_name(value.as_str()),
                    new: r.new_name(value.as_str()),
                };
                if !found.contains(&entry) {
                    found.push(entry);
                }
            }
        }
    }
    (found, both)
}

/// The old names the whole `file`, parsed as `raw`, uses. An error naming both names when the
/// file has a setting under its old and its new name.
pub fn check(
    file: SettingsFile,
    raw: &toml::Value,
) -> std::result::Result<Vec<OldSettingName>, String> {
    match walk(file, raw) {
        (_, Some(both)) => Err(both),
        (found, None) => Ok(found),
    }
}

/// The old names the `pipeline.toml` and `verify.toml` of `repo_root` use, in that order. A file
/// that is missing or doesn't parse gives none: the code that reads it reports that.
pub fn old_names_in(repo_root: &Path) -> Vec<OldSettingName> {
    [SettingsFile::Pipeline, SettingsFile::Verify]
        .into_iter()
        .flat_map(|file| {
            let text = std::fs::read_to_string(repo_root.join(file.path())).unwrap_or_default();
            match toml::from_str::<toml::Value>(&text) {
                Ok(raw) => walk(file, &raw).0,
                Err(_) => Vec::new(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(text: &str) -> toml::Value {
        toml::from_str(text).unwrap()
    }

    #[test]
    fn the_old_names_of_fixes_are_the_ones_config_toml_reads() {
        let old: Vec<&str> = RENAMES
            .iter()
            .filter(|r| r.new == "fixes")
            .map(|r| r.old)
            .collect();
        assert_eq!(old, OLD_FIX_KEYS);
    }

    #[test]
    fn every_rename_is_one_setting_with_a_new_name() {
        for r in RENAMES {
            assert_ne!(r.old, r.new);
            assert_eq!(find(r.file, r.table, r.old), Some((r, true)));
            let (by_new, old) = find(r.file, r.table, r.new).unwrap();
            assert!(!old);
            if r.part {
                // Several old names are parts of one new setting: the new name finds one of them.
                assert!(by_new.part && by_new.new == r.new && by_new.table == r.table);
            } else {
                assert_eq!(by_new, r, "only a part shares its new name");
            }
            assert_eq!(current(r.file, r.table, r.old), r.new);
            assert_eq!(current(r.file, r.table, r.new), r.new);
            for (old, new) in r.values {
                assert_eq!(r.new_value(old), Some(*new));
                assert_eq!(r.old_value(new), Some(*old));
                assert_eq!(r.new_value(new), None, "{new} is no old value");
            }
        }
        assert_eq!(
            current(SettingsFile::Verify, &["review"], "code_names"),
            "code_names"
        );
        // The top-level `base`, the pipeline base's version, keeps its name.
        assert_eq!(find(SettingsFile::Pipeline, &[], "base"), None);
    }

    #[test]
    fn check_lists_each_old_name_with_its_new_one() {
        let found = check(
            SettingsFile::Pipeline,
            &raw(
                "base = \"0.49.0\"\n[ci]\npr_checks = false\n[resources]\nverify = \"s\"\n\
                  [[queue.hold_merge]]\nbase = \"main\"\nreason = \"QA\"\n\
                  [[queue.hold_merge]]\nbase = \"x\"\nreason = \"QA\"\n",
            ),
        )
        .unwrap();
        let pairs: Vec<(&str, &str)> = found
            .iter()
            .map(|o| (o.old.as_str(), o.new.as_str()))
            .collect();
        assert_eq!(
            pairs,
            [
                ("`[ci] pr_checks`", "`[ci] runs_on_prs`"),
                ("`[resources]`", "`[step_pools]`"),
                (
                    "`base` in `[[queue.hold_merge]]`",
                    "`base_branch` in `[[queue.hold_merge]]`"
                ),
            ]
        );
        assert!(found.iter().all(|o| o.file == ".conductor/pipeline.toml"));

        let found = check(
            SettingsFile::Verify,
            &raw(
                "after_review = \"quick\"\n[review]\ncode = \"all-except\"\n\
                  detect_diff = \"full\"\n",
            ),
        )
        .unwrap();
        let pairs: Vec<(&str, &str)> = found
            .iter()
            .map(|o| (o.old.as_str(), o.new.as_str()))
            .collect();
        assert_eq!(
            pairs,
            [
                ("`after_review`", "`checks_after_review`"),
                (
                    "`[review] code = \"all-except\"`",
                    "`[review] files_are_code = \"unless-listed\"`"
                ),
                (
                    "`[review] detect_diff = \"full\"`",
                    "`[review] pick_reviewers_from = \"full-diff\"`"
                ),
            ]
        );
    }

    #[test]
    fn check_lists_nothing_for_the_new_names() {
        let pipeline = raw(
            "base = \"0.49.0\"\n[ci]\nruns_on_prs = false\n[step_pools]\nverify = \"s\"\n\
             [[queue.finish_on_approve]]\nbase_branch = \"main\"\nreason = \"QA\"\n",
        );
        assert_eq!(check(SettingsFile::Pipeline, &pipeline), Ok(vec![]));
        let verify = raw(
            "checks_after_review = \"quick\"\n[review]\nfiles_are_code = \"if-listed\"\n\
             pick_reviewers_from = \"review-scope\"\n",
        );
        assert_eq!(check(SettingsFile::Verify, &verify), Ok(vec![]));
        // A key of the other file is not this file's setting.
        assert_eq!(
            check(SettingsFile::Verify, &raw("[ci]\npr_checks = false\n")),
            Ok(vec![])
        );
    }

    #[test]
    fn check_refuses_each_setting_under_both_names_naming_both() {
        for (file, text, names) in [
            (
                SettingsFile::Pipeline,
                "[ci]\npr_checks = false\nruns_on_prs = false\n",
                &["`[ci] pr_checks`", "`[ci] runs_on_prs`"][..],
            ),
            (
                SettingsFile::Pipeline,
                "[resources]\na = \"s\"\n[step_pools]\nb = \"s\"\n",
                &["`[resources]`", "`[step_pools]`"][..],
            ),
            (
                SettingsFile::Pipeline,
                "[[queue.hold_merge]]\nbase = \"m\"\nreason = \"QA\"\n\
                 [[queue.hold_merge]]\nbase = \"m\"\nbase_branch = \"m\"\nreason = \"QA\"\n",
                &["`[[queue.hold_merge]]` rule 2", "`base`", "`base_branch`"][..],
            ),
            (
                SettingsFile::Pipeline,
                "[[queue.finish_on_approve]]\nbase = \"m\"\nbase_branch = \"m\"\nreason = \"QA\"\n",
                &[
                    "`[[queue.finish_on_approve]]` rule 1",
                    "`base`",
                    "`base_branch`",
                ][..],
            ),
            (
                SettingsFile::Verify,
                "after_review = \"quick\"\nchecks_after_review = \"quick\"\n",
                &["`after_review`", "`checks_after_review`"][..],
            ),
            (
                SettingsFile::Verify,
                "[review]\ncode = \"listed\"\nfiles_are_code = \"if-listed\"\n",
                &["`[review] code`", "`[review] files_are_code`"][..],
            ),
            (
                SettingsFile::Verify,
                "[review]\ndetect_diff = \"full\"\npick_reviewers_from = \"full-diff\"\n",
                &["`[review] detect_diff`", "`[review] pick_reviewers_from`"][..],
            ),
        ] {
            let err = check(file, &raw(text)).unwrap_err();
            for name in names {
                assert!(err.contains(name), "{text}: {err}");
            }
        }
    }

    #[test]
    fn check_lists_the_old_names_of_fixes_and_refuses_one_with_fixes() {
        let found = check(
            SettingsFile::Pipeline,
            &raw("[queue.agent]\nretry = true\nfix_attempts = 1\nfix_hours = 1\n"),
        )
        .unwrap();
        let pairs: Vec<(&str, &str)> = found
            .iter()
            .map(|o| (o.old.as_str(), o.new.as_str()))
            .collect();
        assert_eq!(
            pairs,
            [
                ("`[queue.agent] fix_attempts`", "`[queue.agent] fixes`"),
                ("`[queue.agent] fix_hours`", "`[queue.agent] fixes`"),
            ]
        );
        assert_eq!(
            check(
                SettingsFile::Pipeline,
                &raw("[queue.agent]\nfixes = { attempts = 1, longest = \"1h\" }\n")
            ),
            Ok(vec![])
        );
        for old in ["fix_attempts = 1", "fix_hours = 1"] {
            let err = check(
                SettingsFile::Pipeline,
                &raw(&format!("[queue.agent]\n{old}\nfixes = \"none\"\n")),
            )
            .unwrap_err();
            let key = old.split(' ').next().unwrap();
            assert!(err.contains(&format!("`[queue.agent] {key}`")), "{err}");
            assert!(err.contains("keep only `[queue.agent] fixes`"), "{err}");
        }
    }

    #[test]
    fn check_lists_flaky_budget_secs_as_the_old_name_of_budget() {
        let found = check(
            SettingsFile::Verify,
            &raw("[flaky]\nbudget_secs = 120\n[stages]\ntimeout = 1800\n"),
        )
        .unwrap();
        assert_eq!(
            found,
            [OldSettingName {
                file: ".conductor/verify.toml".to_string(),
                old: "`[flaky] budget_secs`".to_string(),
                new: "`[flaky] budget`".to_string(),
            }]
        );
        assert_eq!(
            check(SettingsFile::Verify, &raw("[flaky]\nbudget = \"120s\"\n")),
            Ok(vec![])
        );
    }

    #[test]
    fn a_bare_number_timeout_is_no_old_name() {
        for text in [
            "[stages]\ntimeout = 1800\n",
            "[commands]\ntest = [{ run = \"x\", timeout = 1800 }]\n",
            "[[test_when]]\npaths = [\"a/**\"]\nrun = \"x\"\ntimeout = 1800\n",
        ] {
            assert_eq!(
                check(SettingsFile::Verify, &raw(text)),
                Ok(vec![]),
                "{text}"
            );
        }
    }

    #[test]
    fn check_refuses_budget_secs_and_budget_together_naming_both() {
        let err = check(
            SettingsFile::Verify,
            &raw("[flaky]\nbudget_secs = 1\nbudget = \"1s\"\n"),
        )
        .unwrap_err();
        assert!(err.contains("`[flaky] budget_secs`"), "{err}");
        assert!(err.contains("`[flaky] budget`"), "{err}");
    }

    #[test]
    fn old_names_in_lists_flaky_budget_secs() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".conductor")).unwrap();
        std::fs::write(
            dir.path().join(".conductor/verify.toml"),
            "[flaky]\nbudget_secs = 120\n",
        )
        .unwrap();
        let found = old_names_in(dir.path());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].file, ".conductor/verify.toml");
        assert_eq!(found[0].old, "`[flaky] budget_secs`");
        assert_eq!(found[0].new, "`[flaky] budget`");
    }

    #[test]
    fn old_names_in_reads_both_files_and_skips_a_missing_or_broken_one() {
        let dir = tempfile::tempdir().unwrap();
        assert!(old_names_in(dir.path()).is_empty());
        std::fs::create_dir_all(dir.path().join(".conductor")).unwrap();
        std::fs::write(
            dir.path().join(".conductor/pipeline.toml"),
            "[ci]\npr_checks = false\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join(".conductor/verify.toml"),
            "after_review = [",
        )
        .unwrap();
        let found = old_names_in(dir.path());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].old, "`[ci] pr_checks`");
        std::fs::write(
            dir.path().join(".conductor/verify.toml"),
            "after_review = \"full\"\n",
        )
        .unwrap();
        let found = old_names_in(dir.path());
        assert_eq!(found.len(), 2);
        assert_eq!(found[1].file, ".conductor/verify.toml");
        assert_eq!(found[1].new, "`checks_after_review`");
    }
}
