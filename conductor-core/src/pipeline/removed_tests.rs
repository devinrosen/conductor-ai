//! The tests a PR removes, renames, moves or flips (#3986), behind
//! `conductor pipeline removed-tests`.
//!
//! review-pr's `detect-removed-tests` step calls it over the whole PR diff, puts the list in
//! the PR body (`## Removed or changed tests`) and passes it to the Test Coverage reviewer,
//! which asks for a cited decision for each removed or flipped test. The listing needs no
//! model call:
//!
//! - **Which files:** every file in `git diff --name-status -M <merge base> <head>` whose path
//!   is a Rust, Swift or JS/TS file, or matches a repo `[[test_pattern]]`'s `paths`. A renamed
//!   file is compared with its old path.
//! - **Which names:** test names are taken from each side's whole content ([`extract_tests`]),
//!   not from the diff hunks, so a PR that only edits test bodies or adds tests reports
//!   nothing. Rust: a `fn` under an attribute whose last path segment is `test` or ends in
//!   `_test`, or is `rstest` or `test_case` (`#[test]`, `#[tokio::test]`, `#[sqlx::test]`,
//!   `#[wasm_bindgen_test]`, …), and a `fn test_*` in a file under a `tests/` directory; a
//!   plain helper there doesn't count. Swift: `func test…(` (XCTest) and a `func` after
//!   `@Test`. JS/TS: `it(`, `test(` and their `.only`/`.skip` forms with a literal string name.
//!   Repo patterns add to these; they never replace them.
//! - **Classification** ([`classify`]): a name gone from a file that appears as a new name in
//!   another file is **moved**. Within a file, the remaining gone and new names are paired by
//!   stemmed-token Jaccard similarity of at least [`RENAME_THRESHOLD`], highest first; a pair
//!   is **flipped** when its names suggest the opposite expectation (an opposite word on each
//!   side, or a negation on one side only, [`is_flip`]) and **renamed** otherwise. An unpaired
//!   gone name is **removed**.
//!
//! The repo patterns come from a git ref (the base branch), never from the PR's own
//! verify.toml: a PR could otherwise change the patterns so its own deleted tests go unseen.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

use regex_lite::Regex;
use serde::Serialize;

use super::accepted_tests::{short, HeldAcceptance, TestChange};
use super::verify_config::{parse_verify_config, TestPattern, VERIFY_CONFIG_PATH};
use super::verify_plan::{git, path_glob_matches};

/// The lowest stemmed-token Jaccard similarity at which a gone and a new test in one file pair
/// as a rename.
pub const RENAME_THRESHOLD: f64 = 0.4;

/// A test gone from the PR with no rename or move.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemovedTest {
    pub file: String,
    pub name: String,
    /// Its line in the base.
    pub line: usize,
}

/// A test renamed in its file: flipped when the names suggest the opposite expectation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChangedTest {
    pub file: String,
    pub old_name: String,
    pub new_name: String,
    /// The new test's line at the head.
    pub line: usize,
}

/// A test that left one file and appears under the same name in another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MovedTest {
    pub from_file: String,
    pub to_file: String,
    pub name: String,
}

/// What `conductor pipeline removed-tests` prints as JSON.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RemovedTestsReport {
    pub removed: Vec<RemovedTest>,
    pub flipped: Vec<ChangedTest>,
    pub renamed: Vec<ChangedTest>,
    pub moved: Vec<MovedTest>,
    /// Why the repo's `[[test_pattern]]` entries were not used, "" when they were (or there
    /// are none). The built-in patterns still ran.
    pub config_error: String,
}

impl RemovedTestsReport {
    /// No test removed, flipped, renamed or moved.
    pub fn is_empty(&self) -> bool {
        self.removed.is_empty()
            && self.flipped.is_empty()
            && self.renamed.is_empty()
            && self.moved.is_empty()
    }

    /// The removed and flipped tests: the ones that need a cited decision.
    pub fn needs_decision(&self) -> usize {
        self.removed.len() + self.flipped.len()
    }

    /// The PR body's `## Removed or changed tests` section, "" when nothing is listed.
    pub fn section(&self) -> String {
        self.section_with(&[])
    }

    /// [`Self::section`], naming who accepted each test in `accepted` and at which commit
    /// (#4312).
    pub fn section_with(&self, accepted: &[HeldAcceptance]) -> String {
        if self.is_empty() {
            return String::new();
        }
        let mut out = vec![
            super::pr_body::REMOVED_TESTS_HEADING.to_string(),
            String::new(),
        ];
        out.push(if self.needs_decision() > 0 {
            "Listed by review-pr from the PR's diff. Each removed or flipped test needs a cited \
             decision (the issue or commit that decided the behaviour goes), which only a person \
             can confirm. Renamed and moved tests keep their expectation and don't block."
                .to_string()
        } else {
            "Listed by review-pr from the PR's diff. These renamed or moved tests keep their \
             expectation and don't block."
                .to_string()
        });
        if !accepted.is_empty() {
            out.push(String::new());
            out.push(
                "A test that a person accepted needs no other decision on this PR while it stays \
                 removed or flipped."
                    .to_string(),
            );
        }
        out.push(String::new());
        for t in &self.flipped {
            out.push(format!(
                "- Flipped: {}: {} → {}{}",
                code(&t.file),
                code(&t.old_name),
                code(&t.new_name),
                accepted_note(accepted, &t.file, &t.old_name, Some(&t.new_name))
            ));
        }
        for t in &self.removed {
            out.push(format!(
                "- Removed: {}: {}{}",
                code(&t.file),
                code(&t.name),
                accepted_note(accepted, &t.file, &t.name, None)
            ));
        }
        for t in &self.renamed {
            out.push(format!(
                "- Renamed: {}: {} → {}",
                code(&t.file),
                code(&t.old_name),
                code(&t.new_name)
            ));
        }
        for t in &self.moved {
            out.push(format!(
                "- Moved: {} from {} to {}",
                code(&t.name),
                code(&t.from_file),
                code(&t.to_file)
            ));
        }
        out.join("\n")
    }
}

/// ` (accepted by … at …, …)` for a listed test that `accepted` holds, else "". `new_name` is a
/// flipped test's.
fn accepted_note(
    accepted: &[HeldAcceptance],
    file: &str,
    name: &str,
    new_name: Option<&str>,
) -> String {
    let kind = match new_name {
        Some(_) => TestChange::Flipped,
        None => TestChange::Removed,
    };
    let Some(a) = accepted.iter().map(|a| &a.test).find(|a| {
        a.kind == kind && a.file == file && a.name == name && a.new_name.as_deref() == new_name
    }) else {
        return String::new();
    };
    let plain_url = |u: &&str| {
        u.starts_with("https://") && !u.contains(|c: char| c.is_whitespace() || "()<>".contains(c))
    };
    let how = match a.url.as_deref().filter(plain_url) {
        Some(url) => format!("[{}]({url})", a.via.label()),
        None => a.via.label().to_string(),
    };
    let who = a.accepted_by.split_whitespace().collect::<Vec<_>>();
    format!(
        " (accepted by {} at {}, {how})",
        code(&who.join(" ")),
        code(short(&a.commit))
    )
}

/// `s` as a markdown code span.
fn code(s: &str) -> String {
    if s.contains('`') {
        format!("`` {s} ``")
    } else {
        format!("`{s}`")
    }
}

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

/// One changed file: its path and content on each side (`None` when it doesn't exist there).
#[derive(Debug, Clone, Default)]
pub struct FileChange {
    pub old_path: Option<String>,
    pub new_path: Option<String>,
    pub old: Option<String>,
    pub new: Option<String>,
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

/// The Rust test functions: see the module docs.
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

// --- classification ----------------------------------------------------------------------

const STOP_WORDS: &[&str] = &[
    "a", "an", "the", "of", "to", "when", "is", "it", "should", "test",
];

const NEGATIONS: &[&str] = &[
    "not", "never", "no", "doesnt", "cannot", "without", "dont", "isnt", "wont", "cant",
];

/// Opposite expectations: a name with a word on one side and its renamed pair with a word on
/// the other is a flip. Compared after [`stem`], and also against adjacent-token pairs, so
/// `re_runs` reads as `reruns`.
const OPPOSITES: &[(&[&str], &[&str])] = &[
    (&["reruns", "retries"], &["refuses"]),
    (&["accepts"], &["rejects"]),
    (&["allows"], &["denies", "blocks", "forbids"]),
    (&["ok"], &["err", "error"]),
    (&["succeeds", "passes"], &["fails"]),
    (&["enables"], &["disables"]),
    (&["includes"], &["excludes"]),
    (&["keeps"], &["drops", "removes"]),
    (&["shows"], &["hides"]),
    (&["valid"], &["invalid"]),
    (&["true"], &["false"]),
    (&["some"], &["none"]),
];

/// A word without its common suffix, so `refuses`, `refused` and `refuse` compare equal.
pub fn stem(word: &str) -> String {
    let w = word.to_ascii_lowercase();
    let n = w.len();
    let mut s = if n > 4 && w.ends_with("ies") {
        format!("{}y", &w[..n - 3])
    } else if n > 5 && w.ends_with("ing") {
        w[..n - 3].to_string()
    } else if n > 4 && (w.ends_with("ed") || w.ends_with("es")) {
        w[..n - 2].to_string()
    } else if n > 3 && w.ends_with('s') && !w.ends_with("ss") {
        w[..n - 1].to_string()
    } else {
        w
    };
    if s.len() > 3 && s.ends_with('e') {
        s.pop();
    }
    s
}

/// The raw words of a test name: snake_case, camelCase, spaces and punctuation split,
/// apostrophes dropped (`doesn't` is one word), lower-cased.
fn words(name: &str) -> Vec<String> {
    let cleaned: String = name.chars().filter(|c| *c != '\'' && *c != '’').collect();
    let chars: Vec<char> = cleaned.chars().collect();
    let mut out = Vec::new();
    let mut cur = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if !c.is_alphanumeric() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            continue;
        }
        let prev = i.checked_sub(1).map(|j| chars[j]);
        let next = chars.get(i + 1).copied();
        let boundary = c.is_uppercase()
            && prev.is_some_and(|p| {
                p.is_lowercase()
                    || p.is_ascii_digit()
                    || (p.is_uppercase() && next.is_some_and(char::is_lowercase))
            });
        if boundary && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
        cur.extend(c.to_lowercase());
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// The stemmed words of a name without the stop words: what renames are paired on.
fn tokens(name: &str) -> BTreeSet<String> {
    words(name)
        .into_iter()
        .filter(|w| !STOP_WORDS.contains(&w.as_str()))
        .map(|w| stem(&w))
        .collect()
}

/// The stemmed words of a name plus each adjacent pair joined: what flips are read from.
fn flip_words(name: &str) -> BTreeSet<String> {
    let ws = words(name);
    let mut out: BTreeSet<String> = ws.iter().map(|w| stem(w)).collect();
    for pair in ws.windows(2) {
        out.insert(stem(&format!("{}{}", pair[0], pair[1])));
    }
    out
}

/// Jaccard similarity of two names' [`tokens`].
pub fn similarity(a: &str, b: &str) -> f64 {
    let (ta, tb) = (tokens(a), tokens(b));
    if ta.is_empty() || tb.is_empty() {
        return 0.0;
    }
    let inter = ta.intersection(&tb).count() as f64;
    let union = ta.union(&tb).count() as f64;
    inter / union
}

/// Whether renaming `old` to `new` suggests the opposite expectation: one side has a word from
/// an [`OPPOSITES`] pair and the other its opposite (and neither has both), or exactly one side
/// has a negation.
pub fn is_flip(old: &str, new: &str) -> bool {
    let (o, n) = (flip_words(old), flip_words(new));
    let has = |set: &BTreeSet<String>, list: &[&str]| list.iter().any(|w| set.contains(&stem(w)));
    for (pos, neg) in OPPOSITES {
        let (op, on) = (has(&o, pos), has(&o, neg));
        let (np, nn) = (has(&n, pos), has(&n, neg));
        if (op && !on && nn && !np) || (on && !op && np && !nn) {
            return true;
        }
    }
    has(&o, NEGATIONS) != has(&n, NEGATIONS)
}

/// One file's gone and new test names, after the multiset difference.
struct FileDiff {
    file: String,
    gone: Vec<(String, usize)>,
    added: Vec<(String, usize)>,
}

/// Classify the changed files' tests: see the module docs. `changes` are in diff order.
pub fn classify(changes: &[FileChange], patterns: &[CompiledPattern]) -> RemovedTestsReport {
    let mut files: Vec<FileDiff> = Vec::new();
    for c in changes {
        let old = match (&c.old_path, &c.old) {
            (Some(p), Some(text)) => extract_tests(p, text, patterns),
            _ => Vec::new(),
        };
        let new = match (&c.new_path, &c.new) {
            (Some(p), Some(text)) => extract_tests(p, text, patterns),
            _ => Vec::new(),
        };
        let mut used = vec![false; new.len()];
        let mut gone = Vec::new();
        for (name, line) in old {
            match (0..new.len()).find(|&j| !used[j] && new[j].0 == name) {
                Some(j) => used[j] = true,
                None => gone.push((name, line)),
            }
        }
        let added = new
            .into_iter()
            .zip(used)
            .filter(|(_, u)| !u)
            .map(|(t, _)| t)
            .collect();
        let file = c
            .new_path
            .clone()
            .or_else(|| c.old_path.clone())
            .unwrap_or_default();
        files.push(FileDiff { file, gone, added });
    }

    let mut report = RemovedTestsReport::default();

    // Moved: a gone name that is a new name in another file.
    for i in 0..files.len() {
        let mut k = 0;
        while k < files[i].gone.len() {
            let name = files[i].gone[k].0.clone();
            let target = (0..files.len()).find_map(|j| {
                (j != i)
                    .then(|| files[j].added.iter().position(|(n, _)| *n == name))
                    .flatten()
                    .map(|pos| (j, pos))
            });
            match target {
                Some((j, pos)) => {
                    files[j].added.remove(pos);
                    files[i].gone.remove(k);
                    report.moved.push(MovedTest {
                        from_file: files[i].file.clone(),
                        to_file: files[j].file.clone(),
                        name,
                    });
                }
                None => k += 1,
            }
        }
    }

    // Renames within a file, highest similarity first.
    for f in &files {
        let mut pairs: Vec<(f64, usize, usize)> = Vec::new();
        for (gi, (g, _)) in f.gone.iter().enumerate() {
            for (ai, (a, _)) in f.added.iter().enumerate() {
                let s = similarity(g, a);
                if s >= RENAME_THRESHOLD {
                    pairs.push((s, gi, ai));
                }
            }
        }
        pairs.sort_by(|x, y| {
            y.0.partial_cmp(&x.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(x.1.cmp(&y.1))
                .then(x.2.cmp(&y.2))
        });
        let mut gone_paired = vec![None; f.gone.len()];
        let mut added_used = vec![false; f.added.len()];
        for (_, gi, ai) in pairs {
            if gone_paired[gi].is_none() && !added_used[ai] {
                gone_paired[gi] = Some(ai);
                added_used[ai] = true;
            }
        }
        for (gi, (g, gline)) in f.gone.iter().enumerate() {
            match gone_paired[gi] {
                Some(ai) => {
                    let (a, aline) = &f.added[ai];
                    let t = ChangedTest {
                        file: f.file.clone(),
                        old_name: g.clone(),
                        new_name: a.clone(),
                        line: *aline,
                    };
                    if is_flip(g, a) {
                        report.flipped.push(t);
                    } else {
                        report.renamed.push(t);
                    }
                }
                None => report.removed.push(RemovedTest {
                    file: f.file.clone(),
                    name: g.clone(),
                    line: *gline,
                }),
            }
        }
    }
    report
}

// --- git ---------------------------------------------------------------------------------

/// `git show <rev>:<path>`: `Ok(None)` when the path isn't in that commit.
pub(crate) fn git_show(repo: &Path, rev: &str, path: &str) -> Result<Option<String>, String> {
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

/// Parse `git diff --name-status -M -z` output into (status letter, old path, new path).
fn parse_name_status(out: &str) -> Vec<(char, Option<String>, Option<String>)> {
    let mut fields = out.split('\0').filter(|f| !f.is_empty());
    let mut entries = Vec::new();
    while let Some(status) = fields.next() {
        let letter = status.chars().next().unwrap_or('M');
        match letter {
            'R' | 'C' => {
                let (Some(old), Some(new)) = (fields.next(), fields.next()) else {
                    break;
                };
                // A copy leaves the original in place: only the new file is a change.
                let old = (letter == 'R').then(|| old.to_string());
                entries.push((letter, old, Some(new.to_string())));
            }
            _ => {
                let Some(path) = fields.next() else { break };
                let p = Some(path.to_string());
                match letter {
                    'A' => entries.push((letter, None, p)),
                    'D' => entries.push((letter, p, None)),
                    _ => entries.push((letter, p.clone(), p)),
                }
            }
        }
    }
    entries
}

/// The repo's `[[test_pattern]]` entries at `rev`: `Ok(vec![])` without a verify.toml there,
/// `Err` (the config error to report) when it can't be read or is invalid.
pub fn patterns_at(repo: &Path, rev: &str) -> Result<Vec<TestPattern>, String> {
    let display = format!("{rev}:{VERIFY_CONFIG_PATH}");
    match git_show(repo, rev, VERIFY_CONFIG_PATH)? {
        None => Ok(Vec::new()),
        Some(text) => parse_verify_config(&text, &display)
            .map(|c| c.test_patterns)
            .map_err(|e| e.to_string()),
    }
}

/// The tests the PR removes, renames, moves or flips: `head` against its merge base with
/// `base`, in `repo`, with the `[[test_pattern]]` entries of `patterns_from`'s verify.toml
/// (none when `None`). `Err` when git can't find the merge base or list the changes; a bad
/// pattern config is only `config_error`.
pub fn removed_tests(
    repo: &Path,
    base: &str,
    head: &str,
    patterns_from: Option<&str>,
) -> Result<RemovedTestsReport, String> {
    let (patterns, config_error) = base_patterns(repo, patterns_from);
    let mut report = list_tests(repo, base, head, &patterns)?;
    report.config_error = config_error;
    Ok(report)
}

/// The compiled `[[test_pattern]]` entries at `patterns_from`, and the config error when they
/// can't be used.
pub(super) fn base_patterns(
    repo: &Path,
    patterns_from: Option<&str>,
) -> (Vec<CompiledPattern>, String) {
    match patterns_from {
        None => (Vec::new(), String::new()),
        Some(rev) => match patterns_at(repo, rev).and_then(|p| compile_patterns(&p)) {
            Ok(p) => (p, String::new()),
            Err(e) => (Vec::new(), e),
        },
    }
}

/// [`removed_tests`] with the patterns already compiled; `config_error` is left empty.
pub(super) fn list_tests(
    repo: &Path,
    base: &str,
    head: &str,
    patterns: &[CompiledPattern],
) -> Result<RemovedTestsReport, String> {
    let merge_base = git(repo, &["merge-base", base, head])?.trim().to_string();
    if merge_base.is_empty() {
        return Err(format!("git merge-base {base} {head} printed nothing"));
    }
    let diff = git(
        repo,
        &["diff", "--name-status", "-M", "-z", &merge_base, head],
    )?;
    let mut changes = Vec::new();
    for (_, old_path, new_path) in parse_name_status(&diff) {
        let wanted = old_path
            .iter()
            .chain(new_path.iter())
            .any(|p| is_candidate(p, patterns));
        if !wanted {
            continue;
        }
        let old = match &old_path {
            Some(p) => git_show(repo, &merge_base, p)?,
            None => None,
        };
        let new = match &new_path {
            Some(p) => git_show(repo, head, p)?,
            None => None,
        };
        changes.push(FileChange {
            old_path,
            new_path,
            old,
            new,
        });
    }
    Ok(classify(&changes, patterns))
}

#[cfg(test)]
mod tests;
