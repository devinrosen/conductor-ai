//! The environment variables the queue runner, its runs and every detached run don't inherit.
//!
//! `CLAUDECODE` (#3999): the runner and a run's engine aren't an agent, also when an agent's shell
//! started them. Cargo's target folder variables (#4673): each worktree builds in its own
//! `target/`, so that parallel runs don't overwrite each other's test binaries.
//!
//! The one list, used by `runner_command`, `spawn_detached` and the drop at the start of `main`.

use std::ffi::OsString;
use std::process::Command;

use conductor_core::queue::actor::AGENT_ENV;

/// Cargo's two variables that move the target folder out of the worktree.
pub const TARGET_DIR_ENV: [&str; 2] = ["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"];

/// Every variable the runner, its runs and a detached run are started without.
pub const DROPPED_FOR_RUNS: [&str; 3] = [AGENT_ENV, TARGET_DIR_ENV[0], TARGET_DIR_ENV[1]];

/// Remove every name of [`DROPPED_FOR_RUNS`] from the environment `cmd` starts with.
pub fn remove_from(cmd: &mut Command) -> &mut Command {
    for name in DROPPED_FOR_RUNS {
        cmd.env_remove(name);
    }
    cmd
}

/// The names of [`TARGET_DIR_ENV`] that `get` finds set, in list order. An empty value counts as
/// set, because cargo would use it.
pub fn set_target_dirs(get: impl Fn(&'static str) -> Option<OsString>) -> Vec<&'static str> {
    TARGET_DIR_ENV
        .into_iter()
        .filter(|name| get(*name).is_some())
        .collect()
}

/// The line `conductor queue run` prints on stderr when it drops the target folder variables
/// `names`, or `None` when none was set.
pub fn dropped_note(names: &[&str]) -> Option<String> {
    if names.is_empty() {
        return None;
    }
    Some(format!(
        "conductor: not passing {} on to the queue's runs: each worktree builds in its own target/",
        names.join(" and ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn getter(
        set: &'static [(&'static str, &'static str)],
    ) -> impl Fn(&str) -> Option<OsString> {
        move |name| {
            set.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| OsString::from(v))
        }
    }

    #[test]
    fn the_list_holds_claudecode_and_both_target_dir_variables() {
        assert_eq!(
            DROPPED_FOR_RUNS,
            ["CLAUDECODE", "CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"]
        );
    }

    #[test]
    fn set_target_dirs_names_the_set_ones_in_list_order_and_counts_empty_as_set() {
        assert!(set_target_dirs(getter(&[])).is_empty());
        assert!(set_target_dirs(getter(&[("CLAUDECODE", "1")])).is_empty());
        assert_eq!(
            set_target_dirs(getter(&[("CARGO_BUILD_TARGET_DIR", "/t")])),
            ["CARGO_BUILD_TARGET_DIR"]
        );
        assert_eq!(
            set_target_dirs(getter(&[
                ("CARGO_BUILD_TARGET_DIR", "/t"),
                ("CARGO_TARGET_DIR", "/u")
            ])),
            ["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"]
        );
        assert_eq!(
            set_target_dirs(getter(&[("CARGO_TARGET_DIR", "")])),
            ["CARGO_TARGET_DIR"]
        );
    }

    #[test]
    fn dropped_note_is_none_without_a_name_and_one_line_naming_each() {
        assert_eq!(dropped_note(&[]), None);
        let one = dropped_note(&["CARGO_TARGET_DIR"]).unwrap();
        assert!(one.contains("CARGO_TARGET_DIR"), "{one}");
        assert!(one.contains("its own target/"), "{one}");
        assert!(!one.contains('\n'), "{one}");
        let two = dropped_note(&["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"]).unwrap();
        assert!(
            two.contains("CARGO_TARGET_DIR and CARGO_BUILD_TARGET_DIR"),
            "{two}"
        );
        assert!(!two.contains('\n'), "{two}");
    }

    #[test]
    fn remove_from_removes_every_name() {
        let mut cmd = Command::new("true");
        remove_from(&mut cmd);
        let envs: Vec<_> = cmd.get_envs().collect();
        for name in DROPPED_FOR_RUNS {
            assert!(
                envs.contains(&(std::ffi::OsStr::new(name), None)),
                "{name}: {envs:?}"
            );
        }
    }
}
