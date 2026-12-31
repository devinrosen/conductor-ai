//! The names of the tests in a file, per language, for the tests a PR lists as proof
//! ([`proof_tests`](super::verify_run::proof_tests)) and for the ones it removes
//! (`conductor_core::pipeline::removed_tests`, which re-exports this and has the tests).

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

use regex_lite::Regex;

use super::verify_config::TestPattern;
use super::verify_plan::path_glob_matches;

/// A repo `[[test_pattern]]`, compiled.
#[derive(Debug, Clone)]
pub struct CompiledPattern {
    pub paths: Vec<String>,
    pub re: Regex,
}

/// Compile the configured patterns; verify.toml's validation already checked each one.
pub fn compile_patterns(patterns: &[TestPattern]) -> Result<Vec<CompiledPattern>, String> {
    patterns
        .iter()
        .map(|p| {
            Regex::new(&p.pattern)
                .map(|re| CompiledPattern {
                    paths: p.paths.clone(),
                    re,
                })
                .map_err(|e| format!("test_pattern `{}`: {e}", p.pattern))
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lang {
    Rust,
    Swift,
    Js,
}

fn lang_of(path: &str) -> Option<Lang> {
    let ext = path.rsplit_once('.').map(|(_, e)| e)?;
    match ext {
        "rs" => Some(Lang::Rust),
        "swift" => Some(Lang::Swift),
        "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" | "mts" | "cts" => Some(Lang::Js),
        _ => None,
    }
}

/// Whether test names are looked for in `path`: a built-in language or a configured pattern.
pub fn is_candidate(path: &str, patterns: &[CompiledPattern]) -> bool {
    lang_of(path).is_some()
        || patterns
            .iter()
            .any(|p| p.paths.iter().any(|g| path_glob_matches(g, path)))
}

/// The test names in `content` (the file at `path`), each with its 1-based line, in order.
/// A name found by two patterns on one line counts once.
pub fn extract_tests(
    path: &str,
    content: &str,
    patterns: &[CompiledPattern],
) -> Vec<(String, usize)> {
    let mut found: Vec<(String, usize)> = match lang_of(path) {
        Some(Lang::Rust) => rust_tests(path, content),
        Some(Lang::Swift) => swift_tests(content),
        Some(Lang::Js) => js_tests(content),
        None => Vec::new(),
    };
    for p in patterns {
        if !p.paths.iter().any(|g| path_glob_matches(g, path)) {
            continue;
        }
        for (i, line) in content.lines().enumerate() {
            for caps in p.re.captures_iter(line) {
                let name = (1..caps.len())
                    .find_map(|g| caps.get(g).map(|m| m.as_str()))
                    .unwrap_or("")
                    .trim();
                if !name.is_empty() {
                    found.push((name.to_string(), i + 1));
                }
            }
        }
    }
    let mut seen = BTreeSet::new();
    found.retain(|(n, l)| seen.insert((n.clone(), *l)));
    found.sort_by_key(|(_, l)| *l);
    found
}

fn is_comment(trimmed: &str) -> bool {
    trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*')
}

/// The Rust test functions: a `fn` under a test attribute, and a `fn test_*` in a file under a
/// `tests/` directory. `conductor_core::pipeline::removed_tests` has the rules in full.
fn rust_tests(path: &str, content: &str) -> Vec<(String, usize)> {
    static FN: OnceLock<Regex> = OnceLock::new();
    let fn_re = FN.get_or_init(|| {
        Regex::new(
            r#"^(?:pub(?:\s*\([^)]*\))?\s+)?(?:(?:const|async|unsafe|extern(?:\s+"[^"]*")?)\s+)*fn\s+([A-Za-z_][A-Za-z0-9_]*)"#,
        )
        .expect("valid regex")
    });
    let segs: Vec<&str> = path.split('/').collect();
    let in_tests_dir = segs[..segs.len().saturating_sub(1)].contains(&"tests");
    let mut out = Vec::new();
    let mut pending = false;
    // Open `[` of an attribute that spans lines.
    let mut attr_depth: i64 = 0;
    for (i, raw) in content.lines().enumerate() {
        let mut line = raw.trim();
        if attr_depth > 0 {
            attr_depth += bracket_balance(line);
            continue;
        }
        // Attributes at the start of the line, then whatever follows them.
        loop {
            if line.starts_with("#[") || line.starts_with("#![") {
                let inner = line.trim_start_matches('#').trim_start_matches('!');
                let close = attr_end(inner);
                if is_test_attribute(&inner[1..]) {
                    pending = true;
                }
                match close {
                    Some(end) => line = inner[end + 1..].trim(),
                    None => {
                        attr_depth = bracket_balance(inner);
                        line = "";
                    }
                }
            } else {
                break;
            }
        }
        if line.is_empty() || is_comment(line) {
            continue;
        }
        if let Some(caps) = fn_re.captures(line) {
            let name = caps[1].to_string();
            if pending || (in_tests_dir && name.starts_with("test_")) {
                out.push((name, i + 1));
            }
        }
        pending = false;
    }
    out
}

/// `[` minus `]` on a line.
fn bracket_balance(s: &str) -> i64 {
    s.chars().fold(0, |n, c| match c {
        '[' => n + 1,
        ']' => n - 1,
        _ => n,
    })
}

/// The byte index of the `]` closing the attribute that starts at `s`'s `[`.
fn attr_end(s: &str) -> Option<usize> {
    let mut depth = 0i64;
    for (i, c) in s.char_indices() {
        match c {
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// An attribute body (after `#[`) whose path's last segment is `test`, ends in `_test`, or is
/// `rstest` or `test_case`.
fn is_test_attribute(body: &str) -> bool {
    let path: String = body
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == ':')
        .collect();
    let last = path.rsplit("::").next().unwrap_or("");
    last == "test" || last.ends_with("_test") || last == "rstest" || last == "test_case"
}

/// XCTest `func test…(` and Swift Testing `@Test … func name`.
fn swift_tests(content: &str) -> Vec<(String, usize)> {
    static FUNC: OnceLock<Regex> = OnceLock::new();
    static TEST_ATTR: OnceLock<Regex> = OnceLock::new();
    let func = FUNC.get_or_init(|| {
        Regex::new(r"\bfunc\s+([A-Za-z_][A-Za-z0-9_]*)\s*[(<]").expect("valid regex")
    });
    let attr = TEST_ATTR.get_or_init(|| Regex::new(r"@Test\b").expect("valid regex"));
    let mut out = Vec::new();
    let mut pending = false;
    for (i, raw) in content.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || is_comment(line) {
            continue;
        }
        if attr.is_match(line) {
            pending = true;
        }
        if let Some(caps) = func.captures(line) {
            let name = caps[1].to_string();
            if pending || is_xctest_name(&name) {
                out.push((name, i + 1));
            }
            pending = false;
        }
    }
    out
}

/// `test` followed by an upper-case letter, a digit or `_`, or `test` alone.
fn is_xctest_name(name: &str) -> bool {
    name.strip_prefix("test")
        .is_some_and(|r| r.chars().next().is_some_and(|c| !c.is_ascii_lowercase()))
}

/// `it(`, `test(` and their `.only`, `.skip`, … forms with a literal string name.
fn js_tests(content: &str) -> Vec<(String, usize)> {
    static CALL: OnceLock<Regex> = OnceLock::new();
    let call = CALL.get_or_init(|| {
        Regex::new(
            r#"(?:^|[^A-Za-z0-9_.$])(?:it|test)(?:\.(?:only|skip|concurrent|failing|todo))?\s*\(\s*(?:'((?:[^'\\]|\\.)*)'|"((?:[^"\\]|\\.)*)"|`([^`$]*)`)"#,
        )
        .expect("valid regex")
    });
    let mut out = Vec::new();
    for (i, raw) in content.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || is_comment(line) {
            continue;
        }
        for caps in call.captures_iter(line) {
            if let Some(m) = (1..=3).find_map(|g| caps.get(g)) {
                out.push((m.as_str().to_string(), i + 1));
            }
        }
    }
    out
}

/// `git show <rev>:<path>`: `Ok(None)` when the path isn't in that commit.
pub fn git_show(repo: &Path, rev: &str, path: &str) -> Result<Option<String>, String> {
    let out = Command::new("git")
        .arg("show")
        .arg(format!("{rev}:{path}"))
        .current_dir(repo)
        .output()
        .map_err(|e| format!("could not run git show: {e}"))?;
    if out.status.success() {
        return Ok(Some(String::from_utf8_lossy(&out.stdout).into_owned()));
    }
    let err = String::from_utf8_lossy(&out.stderr);
    if err.contains("does not exist in")
        || err.contains("exists on disk, but not in")
        || (err.contains("path '") && err.contains("does not exist"))
    {
        return Ok(None);
    }
    Err(format!("git show {rev}:{path} failed: {}", err.trim()))
}
