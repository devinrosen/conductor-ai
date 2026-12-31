//! Which tests are near a review fix (#4367), for `conductor pipeline quick-check`.
//!
//! [`near`] is a pure function of the files the fix changed. The first rule that matches a file
//! decides it:
//!
//! | File | Result |
//! |---|---|
//! | `Cargo.toml`, `Cargo.lock`, `build.rs`, `rust-toolchain.toml`, `migrations.rs`, anything under `.config/`, `.cargo/` or a `migrations` folder | the full verify |
//! | under a `[path_crates]` key | the full verify: the key asks for whole crates |
//! | under a `[path_tests]` key | the key's filters |
//! | `<crate>/src/a/b.rs`, `a/b/mod.rs` | the tests under `a::b::` |
//! | `<crate>/tests/x.rs`, `<crate>/tests/x/main.rs` | the tests of the binary `x` |
//! | `*.md`, or under `docs/` | none |
//! | anything else (`lib.rs`, `main.rs`, `src/bin/`, a test helper, a snapshot, a fixture) | the full verify |
//!
//! One file that asks for the full verify decides for the whole fix. So does `[commands]`: there
//! are no crates or modules to go by.

use crate::pipeline::verify_config::VerifyConfig;
use crate::pipeline::verify_plan::{crate_of, path_crates_of, path_tests_of, CrateDir};

/// The tests of one crate that are near the fix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NearTests {
    pub krate: String,
    /// The nextest filter expression.
    pub filter: String,
    /// The filter may select no test: the file's place named it, and a module without tests is
    /// normal. A `[path_tests]` filter that selects nothing is a mistake in verify.toml.
    pub may_be_empty: bool,
}

/// What a fix needs on the machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Near {
    /// The full verify, and why.
    Full(String),
    /// Only documents changed, or nothing: no check.
    Docs,
    /// The build, lint and these tests, in the crates' order; no crate when only a deleted test
    /// file changed.
    Tests(Vec<NearTests>),
}

/// What one file asks for.
enum Rule {
    Full(&'static str),
    Docs,
    /// None for a deleted test file.
    Tests(Vec<NearTests>),
}

/// The tests near the files `changed`. `exists` says whether a file is still there.
pub fn near(
    changed: &[String],
    cfg: &VerifyConfig,
    crates: &[CrateDir],
    exists: impl Fn(&str) -> bool,
) -> Near {
    if cfg.commands.is_some() {
        return Near::Full(
            "verify.toml has [commands], so no test can be picked by its file".into(),
        );
    }
    let mut found: Vec<NearTests> = Vec::new();
    let mut only_docs = true;
    for path in changed {
        match rule(path, cfg, crates, &exists) {
            Rule::Full(why) => return Near::Full(format!("{path}: {why}")),
            Rule::Docs => {}
            Rule::Tests(tests) => {
                only_docs = false;
                for t in tests {
                    if !found.contains(&t) {
                        found.push(t);
                    }
                }
            }
        }
    }
    if only_docs {
        return Near::Docs;
    }
    Near::Tests(
        crates
            .iter()
            .filter_map(|c| {
                let of: Vec<&NearTests> = found.iter().filter(|t| t.krate == c.name).collect();
                if of.is_empty() {
                    return None;
                }
                let filters: Vec<String> = of.iter().map(|t| format!("({})", t.filter)).collect();
                Some(NearTests {
                    krate: c.name.clone(),
                    filter: match of.as_slice() {
                        [one] => one.filter.clone(),
                        _ => filters.join(" | "),
                    },
                    may_be_empty: of.iter().all(|t| t.may_be_empty),
                })
            })
            .collect(),
    )
}

fn rule(
    path: &str,
    cfg: &VerifyConfig,
    crates: &[CrateDir],
    exists: &impl Fn(&str) -> bool,
) -> Rule {
    let folders: Vec<&str> = path.split('/').collect();
    let (name, folders) = match folders.split_last() {
        Some((name, folders)) => (*name, folders),
        None => return Rule::Full("not a path"),
    };
    if matches!(
        name,
        "Cargo.toml" | "Cargo.lock" | "build.rs" | "rust-toolchain.toml" | "rust-toolchain"
    ) || folders.iter().any(|f| matches!(*f, ".config" | ".cargo"))
    {
        return Rule::Full("it can change how every crate is built or tested");
    }
    if folders.contains(&"migrations") || name == "migrations.rs" {
        return Rule::Full("a migration can change what any test reads");
    }
    if !path_crates_of(path, cfg).is_empty() {
        return Rule::Full("[path_crates] asks for whole crates");
    }
    let named = path_tests_of(path, cfg);
    if !named.is_empty() {
        return Rule::Tests(
            named
                .into_iter()
                .map(|(krate, filter)| NearTests {
                    krate: krate.to_string(),
                    filter: filter.to_string(),
                    may_be_empty: false,
                })
                .collect(),
        );
    }
    if let Some(tests) = tests_of_rust_file(path, crates, exists) {
        return Rule::Tests(tests);
    }
    if name.ends_with(".md") || folders.first() == Some(&"docs") {
        return Rule::Docs;
    }
    Rule::Full("nothing says which tests are near it")
}

/// The tests a Rust file's place in its crate names; `None` when it names none.
fn tests_of_rust_file(
    path: &str,
    crates: &[CrateDir],
    exists: &impl Fn(&str) -> bool,
) -> Option<Vec<NearTests>> {
    let krate = crate_of(path, crates)?;
    let dir = &crates.iter().find(|c| c.name == krate)?.dir;
    let in_crate = if dir == "." {
        path
    } else {
        path.strip_prefix(dir.as_str())?.strip_prefix('/')?
    };
    let parts: Vec<&str> = in_crate.strip_suffix(".rs")?.split('/').collect();
    let filter = match parts.as_slice() {
        ["src", "bin", ..] | ["src", "lib" | "main" | "mod"] => return None,
        ["src", module @ .., "mod"] | ["src", module @ ..] if !module.is_empty() => {
            let module: Vec<String> = module.iter().map(|m| regex_lite::escape(m)).collect();
            format!("test(/^{}::/)", module.join("::"))
        }
        ["tests", binary] | ["tests", binary, "main"] => {
            // nextest may refuse a filter that names a binary the build doesn't have.
            if !exists(path) {
                return Some(Vec::new());
            }
            format!("binary(={binary})")
        }
        _ => return None,
    };
    Some(vec![NearTests {
        krate: krate.to_string(),
        filter,
        may_be_empty: true,
    }])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::verify_config::parse_verify_config;

    const CONFIG: &str = r#"crates = ["core", "cli"]
[path_crates]
"shared/" = ["core"]
[path_tests."data/"]
core = "test(/^data::/)"
cli = "binary(data)"
"#;

    fn near_in(config: &str, changed: &[&str], gone: &[&str]) -> Near {
        let cfg = parse_verify_config(config, "verify.toml").unwrap();
        let crates = [
            CrateDir::new("core", "crates/core"),
            CrateDir::new("cli", "cli"),
        ];
        let changed: Vec<String> = changed.iter().map(|s| s.to_string()).collect();
        near(&changed, &cfg, &crates, |p| !gone.contains(&p))
    }

    /// `(crate, filter, may be empty)` of a fix that has near tests.
    fn tests(changed: &[&str]) -> Vec<NearTests> {
        match near_in(CONFIG, changed, &[]) {
            Near::Tests(t) => t,
            other => panic!("{changed:?}: {other:?}"),
        }
    }

    fn one(krate: &str, filter: &str, empty: bool) -> Vec<NearTests> {
        vec![NearTests {
            krate: krate.to_string(),
            filter: filter.to_string(),
            may_be_empty: empty,
        }]
    }

    #[test]
    fn a_source_file_names_its_module() {
        for (path, filter) in [
            ("crates/core/src/a.rs", "test(/^a::/)"),
            ("crates/core/src/a/b.rs", "test(/^a::b::/)"),
            ("crates/core/src/a/b/mod.rs", "test(/^a::b::/)"),
            ("crates/core/src/a/b/tests.rs", "test(/^a::b::tests::/)"),
            ("crates/core/src/a.b/c.rs", r"test(/^a\.b::c::/)"),
        ] {
            assert_eq!(tests(&[path]), one("core", filter, true), "{path}");
        }
    }

    #[test]
    fn a_test_file_names_its_binary_unless_it_is_gone() {
        for path in ["cli/tests/x.rs", "cli/tests/x/main.rs"] {
            assert_eq!(tests(&[path]), one("cli", "binary(=x)", true), "{path}");
            assert_eq!(near_in(CONFIG, &[path], &[path]), Near::Tests(vec![]));
        }
    }

    #[test]
    fn path_tests_names_its_filters_also_for_a_document() {
        for path in ["data/x.json", "data/README.md"] {
            assert_eq!(
                tests(&[path]),
                [
                    one("core", "test(/^data::/)", false),
                    one("cli", "binary(data)", false)
                ]
                .concat(),
                "{path}"
            );
        }
    }

    #[test]
    fn a_crates_filters_are_joined_once_each() {
        assert_eq!(
            tests(&[
                "cli/src/z.rs",
                "crates/core/src/a.rs",
                "crates/core/src/a/mod.rs",
                "crates/core/src/b.rs",
                "docs/x.html",
            ]),
            [
                one("core", "(test(/^a::/)) | (test(/^b::/))", true),
                one("cli", "test(/^z::/)", true)
            ]
            .concat()
        );
        // An empty selection is a mistake as soon as a [path_tests] filter is in it.
        assert_eq!(
            tests(&["crates/core/src/a.rs", "data/x"])[0],
            one("core", "(test(/^a::/)) | (test(/^data::/))", false)[0]
        );
    }

    #[test]
    fn documents_need_no_check() {
        for changed in [
            &["README.md", "docs/a/b.svg", "crates/core/README.md"][..],
            &[],
        ] {
            assert_eq!(near_in(CONFIG, changed, &[]), Near::Docs, "{changed:?}");
        }
    }

    #[test]
    fn one_file_that_cant_be_placed_asks_for_the_full_verify() {
        for path in [
            "Cargo.toml",
            "Cargo.lock",
            "cli/Cargo.toml",
            "cli/build.rs",
            "rust-toolchain.toml",
            ".config/nextest.toml",
            ".cargo/config.toml",
            "crates/core/src/db/migrations/v2.sql",
            "crates/core/src/db/migrations/mod.rs",
            "crates/core/src/db/migrations.rs",
            "shared/x.rs",
            "cli/src/lib.rs",
            "cli/src/main.rs",
            "cli/src/bin/tool.rs",
            "cli/tests/common/mod.rs",
            "cli/tests/x/helper.rs",
            "cli/tests/snapshots/x__a.snap",
            "cli/src/template.txt",
            "elsewhere/src/a.rs",
            "script.sh",
        ] {
            match near_in(CONFIG, &["README.md", "cli/src/a.rs", path], &[]) {
                Near::Full(why) => assert!(why.starts_with(&format!("{path}: ")), "{why}"),
                other => panic!("{path}: {other:?}"),
            }
        }
    }

    #[test]
    fn command_mode_has_no_near_tests() {
        let near = near_in("[commands]\ntest = [\"make test\"]", &["README.md"], &[]);
        assert!(matches!(near, Near::Full(why) if why.contains("[commands]")));
    }

    #[test]
    fn a_root_package_is_placed_too() {
        let cfg = parse_verify_config("", "verify.toml").unwrap();
        let crates = [CrateDir::new("app", ".")];
        let of = |p: &str| near(&[p.to_string()], &cfg, &crates, |_| true);
        assert_eq!(
            of("src/a.rs"),
            Near::Tests(vec![NearTests {
                krate: "app".into(),
                filter: "test(/^a::/)".into(),
                may_be_empty: true
            }])
        );
        assert_eq!(of("docs/x.rs"), Near::Docs);
        assert!(matches!(of("examples/x.rs"), Near::Full(_)));
    }
}
