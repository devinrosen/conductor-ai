//! Which tests of a crate still have to run on this machine after CI ran some of them (#4364):
//! the machine's own list (`cargo nextest list`), less the tests CI's list says passed, as a
//! nextest filter expression.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

/// The longest filter expression passed on the command line, in bytes (Linux allows 128 KiB for
/// one argument).
pub const MAX_FILTER_BYTES: usize = 100_000;

/// One test: nextest's binary ID and the test's name in that binary.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TestId {
    pub binary: String,
    pub name: String,
}

impl std::fmt::Display for TestId {
    /// `<binary ID> <test name>`, as nextest prints a test and CI's lists hold it.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.binary, self.name)
    }
}

/// The tests of a list file, `<binary ID> <test name>` per line; an empty file is an empty
/// list. A line that isn't such a pair makes the whole list unreadable.
pub fn parse_lines(text: &str) -> Result<BTreeSet<TestId>, String> {
    text.lines()
        .map(|l| match l.split_once(' ') {
            Some((b, n)) if !b.is_empty() && !n.trim().is_empty() => Ok(TestId {
                binary: b.to_string(),
                name: n.to_string(),
            }),
            _ => Err(format!(
                "`{}` is not a binary ID and a test name",
                l.chars().take(80).collect::<String>()
            )),
        })
        .collect()
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct ListJson {
    rust_suites: BTreeMap<String, SuiteJson>,
}

#[derive(Deserialize)]
struct SuiteJson {
    #[serde(default)]
    testcases: BTreeMap<String, CaseJson>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct CaseJson {
    #[serde(default)]
    ignored: bool,
    filter_match: MatchJson,
}

#[derive(Deserialize)]
struct MatchJson {
    status: String,
}

/// The tests `cargo nextest list --message-format json` selects: those its filter matches,
/// without the ignored ones, which `cargo nextest run` doesn't run.
pub fn parse_nextest_list(json: &str) -> Result<BTreeSet<TestId>, String> {
    let list: ListJson = serde_json::from_str(json.trim()).map_err(|e| e.to_string())?;
    Ok(list
        .rust_suites
        .into_iter()
        .flat_map(|(binary, suite)| {
            suite
                .testcases
                .into_iter()
                .filter(|(_, c)| !c.ignored && c.filter_match.status == "matches")
                .map(move |(name, _)| TestId {
                    binary: binary.clone(),
                    name,
                })
        })
        .collect())
}

/// What to pass to nextest so that `rest` runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestFilter {
    /// The expression; `None`: the crate's original selection, whole.
    pub expr: Option<String>,
    /// Why more than `rest` runs, when it does.
    pub note: Option<String>,
}

fn safe_name(s: &str) -> bool {
    s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':'))
}

fn safe_binary(s: &str) -> bool {
    s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '-' | '.' | '/'))
}

/// The expression selecting `rest`, a part of `selected` (the crate's selection on this
/// machine). A binary with nothing taken away is selected whole, and so is one with a test name
/// that would need quoting; an expression that would be too long, or a binary ID that would
/// need quoting, falls back to the whole selection.
pub fn rest_filter(selected: &BTreeSet<TestId>, rest: &BTreeSet<TestId>) -> RestFilter {
    let whole = |why: &str| RestFilter {
        expr: None,
        note: Some(format!("every selected test runs: {why}")),
    };
    let mut by_binary: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for t in rest {
        by_binary.entry(&t.binary).or_default().push(&t.name);
    }
    let mut parts = Vec::new();
    let mut widened = Vec::new();
    for (binary, names) in by_binary {
        if !safe_binary(binary) {
            return whole("a binary's ID can't be written in a filter");
        }
        let total = selected.iter().filter(|t| t.binary == binary).count();
        if names.len() == total {
            parts.push(format!("binary_id(={binary})"));
        } else if names.iter().any(|n| !safe_name(n)) {
            widened.push(binary);
            parts.push(format!("binary_id(={binary})"));
        } else {
            let tests: Vec<String> = names.iter().map(|n| format!("test(={n})")).collect();
            parts.push(format!("(binary_id(={binary}) & ({}))", tests.join(" | ")));
        }
    }
    let expr = parts.join(" | ");
    if expr.len() > MAX_FILTER_BYTES {
        return whole("the list of tests is too long for one filter");
    }
    RestFilter {
        expr: Some(expr),
        note: (!widened.is_empty()).then(|| {
            format!(
                "all of {} runs: a test's name can't be written in a filter",
                widened.join(", ")
            )
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(items: &[&str]) -> BTreeSet<TestId> {
        parse_lines(&items.join("\n")).unwrap()
    }

    #[test]
    fn the_nextest_list_keeps_the_matching_tests_that_arent_ignored() {
        let json = r#"{"rust-build-meta": {}, "test-count": 4, "rust-suites": {
          "a": {"package-name": "a", "testcases": {
            "m::one": {"kind": "test", "ignored": false, "filter-match": {"status": "matches"}},
            "m::two": {"ignored": false, "filter-match": {"status": "mismatch", "reason": "expression"}},
            "m::slow": {"ignored": true, "filter-match": {"status": "matches"}}}},
          "a::cli": {"testcases": {
            "runs": {"ignored": false, "filter-match": {"status": "matches"}}}},
          "b": {"status": "skipped", "testcases": {}}}}"#;
        assert_eq!(
            parse_nextest_list(json).unwrap(),
            ids(&["a m::one", "a::cli runs"])
        );
        assert!(parse_nextest_list("error: no such command").is_err());
        assert!(parse_nextest_list("{}").is_err());
    }

    #[test]
    fn a_list_file_is_read_whole_or_not_at_all() {
        assert_eq!(parse_lines("").unwrap(), BTreeSet::new());
        assert_eq!(ids(&["a::cli x::y"]).first().unwrap().binary, "a::cli");
        assert!(parse_lines("a x\n<html>\n").is_err());
        assert!(parse_lines("a x\n\nb y\n").is_err());
        assert!(parse_lines("a  \n").is_err());
    }

    #[test]
    fn the_rest_is_selected_by_binary_and_test() {
        let selected = ids(&["a m::one", "a m::two", "a m::three", "a::mac only"]);
        let rest = ids(&["a m::two", "a m::three", "a::mac only"]);
        assert_eq!(
            rest_filter(&selected, &rest),
            RestFilter {
                expr: Some(
                    "(binary_id(=a) & (test(=m::three) | test(=m::two))) | binary_id(=a::mac)"
                        .to_string()
                ),
                note: None,
            }
        );
    }

    #[test]
    fn a_name_that_needs_quoting_widens_to_its_binary_and_says_so() {
        let got = rest_filter(&ids(&["a x (1)", "a y"]), &ids(&["a x (1)"]));
        assert_eq!(got.expr.as_deref(), Some("binary_id(=a)"));
        assert!(got.note.unwrap().contains("all of a runs"));
        let got = rest_filter(&ids(&["a,b x", "a y"]), &ids(&["a,b x"]));
        assert_eq!(got.expr, None);
        assert!(got.note.unwrap().contains("every selected test runs"));
    }

    #[test]
    fn a_too_long_expression_falls_back_to_the_whole_selection() {
        let name = "n".repeat(100);
        let selected: Vec<String> = (0..1100).map(|i| format!("a {name}{i}")).collect();
        let selected = parse_lines(&selected.join("\n")).unwrap();
        let mut rest = selected.clone();
        rest.pop_first();
        let got = rest_filter(&selected, &rest);
        assert_eq!(got.expr, None);
        assert!(got.note.unwrap().contains("too long"));
    }
}
