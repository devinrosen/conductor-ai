//! The basic modules use nothing above them (#4708), a test over the sources.
//!
//! The basic modules are the ones all of conductor stands on: errors, settings, the database, git,
//! GitHub and the small types they share. They use each other and nothing else of the crate, so
//! that they can become a crate of their own. The check reads each one's files, without comments
//! and the items under `#[cfg(test)]`, and lists every `crate::` or `super::` path that leads to
//! another module.
//!
//! When it fails, move the piece that the basic module needs down into a basic module, and
//! re-export it from its old place. Don't pass the link through another module.

use std::path::Path;

/// The basic modules that #4708 names. **None may be taken off.**
const BASIC: [&str; 12] = [
    "error",
    "config",
    "db_base",
    "github",
    "github_deps",
    "private_names",
    "git",
    "retry",
    "process_utils",
    "process_group",
    "disk",
    "text_util",
];

/// The modules that joined them, with what the basic modules needed from above. A module that uses
/// only basic modules may join. **None may be taken off.**
const JOINED: [&str; 6] = [
    "refusals",
    "queue_settings",
    "watch_modes",
    "notify_catalog",
    "ticket_input",
    "registered_repo",
];

/// What the basic modules use of `lib.rs` itself.
const FROM_LIB: [&str; 2] = ["new_id", "impl_sql_enum"];

#[test]
fn basic_modules_use_only_basic_modules() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let basic: Vec<&str> = BASIC.into_iter().chain(JOINED).collect();
    let found = broken_links(&basic, |file| std::fs::read_to_string(src.join(file)).ok());
    assert!(
        found.is_empty(),
        "a basic module may use only basic modules (conductor-core/src/layers.rs):\n{}",
        found.join("\n")
    );
}

/// Every place in the modules `basic` that uses something else of the crate, as
/// `<file>:<line> uses <name>`. `read` gives the text of a file under `src/`, `None` when there is
/// none.
fn broken_links(basic: &[&str], read: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let mut found = Vec::new();
    // Each module still to read: its path from the crate root, and the files it can be in.
    let mut unread: Vec<(Vec<String>, [String; 2])> = basic
        .iter()
        .map(|name| {
            // `lib.rs` gives `db_base` the folder `db`.
            let folder = if *name == "db_base" { "db" } else { *name };
            (vec![name.to_string()], files_of(folder))
        })
        .collect();
    while let Some((module, files)) = unread.pop() {
        let Some((file, text)) = files.iter().find_map(|f| Some((f, read(f)?))) else {
            panic!("no file for the module {}", module.join("::"));
        };
        let uses = Uses::read(&without_test_items(&tokens(&text)), &module);
        for (line, name) in uses.of_the_crate {
            if !basic.contains(&name.as_str()) && !FROM_LIB.contains(&name.as_str()) {
                found.push((file.clone(), line, name));
            }
        }
        let folder = file
            .strip_suffix("/mod.rs")
            .or_else(|| file.strip_suffix(".rs"))
            .unwrap_or(file);
        for child in uses.children {
            let files = files_of(&format!("{folder}/{}", child.join("/")));
            unread.push(([module.clone(), child].concat(), files));
        }
    }
    found.sort();
    found.dedup();
    found
        .into_iter()
        .map(|(file, line, name)| format!("{file}:{line} uses {name}"))
        .collect()
}

/// The two files that a module can be in, by its path without an extension.
fn files_of(path: &str) -> [String; 2] {
    [format!("{path}.rs"), format!("{path}/mod.rs")]
}

/// What a source file uses of the crate, and the modules it declares in files of their own.
#[derive(Default)]
struct Uses {
    /// The first name after the crate root of each path that reaches it, with its line.
    of_the_crate: Vec<(usize, String)>,
    /// Each `mod x;`, as its path from the file's module.
    children: Vec<Vec<String>>,
}

impl Uses {
    /// Read the `tokens` of the file of `module`.
    fn read(tokens: &[Token<'_>], module: &[String]) -> Self {
        let mut uses = Self::default();
        // The inline modules around the current token, each with the braces open before it.
        let mut inline: Vec<(usize, String)> = Vec::new();
        let mut open = 0usize;
        let mut at = 0;
        while at < tokens.len() {
            let names = || inline.iter().map(|(_, name)| name.clone());
            match (text(tokens, at), text(tokens, at + 1), text(tokens, at + 2)) {
                ("mod", name, ";") => {
                    let child = names().chain([name.to_string()]).collect();
                    uses.children.push(child);
                }
                ("mod", name, "{") => inline.push((open, name.to_string())),
                ("{", ..) => open += 1,
                ("}", ..) => {
                    open = open.saturating_sub(1);
                    if inline.last().is_some_and(|(before, _)| *before == open) {
                        inline.pop();
                    }
                }
                ("crate" | "super" | "self", "::", _) => {
                    let here = module.iter().cloned().chain(names()).collect();
                    at = uses.read_path(tokens, at, here);
                    continue;
                }
                _ => {}
            }
            at += 1;
        }
        uses
    }

    /// Read the path or the `{…}` group at `at`, as seen from the module `from`, up to its first
    /// name that isn't `crate`, `super` or `self`. Returns the index after what was read.
    fn read_path(&mut self, tokens: &[Token<'_>], mut at: usize, mut from: Vec<String>) -> usize {
        loop {
            match text(tokens, at) {
                "" => return at,
                "{" => {
                    let end = after_group(tokens, at);
                    at += 1;
                    while at + 1 < end {
                        at = self.read_path(tokens, at, from.clone());
                        // The rest of this member of the group.
                        while at + 1 < end && text(tokens, at) != "," {
                            at = match text(tokens, at) {
                                "{" => after_group(tokens, at),
                                _ => at + 1,
                            };
                        }
                        at += 1;
                    }
                    return end;
                }
                "crate" => from.clear(),
                "super" => {
                    from.pop();
                }
                "self" => {}
                name => {
                    if from.is_empty() {
                        self.of_the_crate.push((tokens[at].line, name.to_string()));
                    }
                    return at + 1;
                }
            }
            if text(tokens, at + 1) != "::" {
                return at + 1;
            }
            at += 2;
        }
    }
}

// ── Reading Rust ────────────────────────────────────────────────────────────

/// A word, `::` or a single other character of the code.
#[derive(Clone, Copy)]
struct Token<'a> {
    text: &'a str,
    line: usize,
}

/// The text of the token at `at`, empty after the last one.
fn text<'a>(tokens: &[Token<'a>], at: usize) -> &'a str {
    tokens.get(at).map_or("", |t| t.text)
}

/// The code of a Rust source, without comments, characters and strings. The words of a string in
/// an attribute are kept: serde and schemars take paths there.
fn tokens(source: &str) -> Vec<Token<'_>> {
    let mut tokens: Vec<Token<'_>> = Vec::new();
    // How many brackets of an attribute are open.
    let mut attribute = 0usize;
    let mut line = 1;
    let mut rest = source;
    while !rest.is_empty() {
        let (kind, len) = next_piece(rest);
        let (piece, after) = rest.split_at(len);
        match kind {
            Piece::Code => {
                let starts_attribute = match tokens.as_slice() {
                    [.., last] if last.text == "#" => true,
                    [.., hash, last] => hash.text == "#" && last.text == "!",
                    _ => false,
                };
                if piece == "[" && (attribute > 0 || starts_attribute) {
                    attribute += 1;
                } else if piece == "]" {
                    attribute = attribute.saturating_sub(1);
                }
                tokens.push(Token { text: piece, line });
            }
            Piece::String if attribute > 0 => {
                tokens.extend(words_in_string(piece).into_iter().map(|t| Token {
                    line: line + t.line - 1,
                    ..t
                }));
            }
            Piece::String | Piece::Other => {}
        }
        line += piece.matches('\n').count();
        rest = after;
    }
    tokens
}

/// The words and `::` in a string literal.
fn words_in_string(literal: &str) -> Vec<Token<'_>> {
    let inner = literal
        .find('"')
        .zip(literal.rfind('"'))
        .and_then(|(start, end)| literal.get(start + 1..end))
        .unwrap_or_default();
    let mut words = tokens(inner);
    words.retain(|t| t.text == "::" || word_len(t.text) > 0);
    words
}

/// What the next characters of a source are.
enum Piece {
    Code,
    String,
    /// White space, a comment or a character literal.
    Other,
}

/// The kind and the length of the piece at the start of `rest`, which isn't empty.
fn next_piece(rest: &str) -> (Piece, usize) {
    if rest.starts_with("//") {
        return (Piece::Other, rest.find('\n').unwrap_or(rest.len()));
    }
    if rest.starts_with("/*") {
        return (Piece::Other, block_comment_len(rest));
    }
    if let Some(len) = string_len(rest) {
        return (Piece::String, len);
    }
    if let Some(len) = char_len(rest) {
        return (Piece::Other, len);
    }
    if rest.starts_with("::") {
        return (Piece::Code, 2);
    }
    match (word_len(rest), rest.chars().next()) {
        (0, Some(c)) if c.is_whitespace() => (Piece::Other, c.len_utf8()),
        (0, Some(c)) => (Piece::Code, c.len_utf8()),
        (len, _) => (Piece::Code, len),
    }
}

/// The length of the word at the start of `rest`, 0 when there is none.
fn word_len(rest: &str) -> usize {
    rest.find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(rest.len())
}

/// The length of the block comment at the start of `rest`; block comments nest.
fn block_comment_len(rest: &str) -> usize {
    let mut depth = 0usize;
    let mut at = 0;
    while at < rest.len() {
        let bytes = &rest.as_bytes()[at..];
        if bytes.starts_with(b"/*") {
            depth += 1;
            at += 2;
        } else if bytes.starts_with(b"*/") {
            depth -= 1;
            at += 2;
            if depth == 0 {
                return at;
            }
        } else {
            at += 1;
        }
    }
    rest.len()
}

/// The length of the string literal at the start of `rest`, raw and byte strings included.
fn string_len(rest: &str) -> Option<usize> {
    let quoted = rest.trim_start_matches(['b', 'c', 'r', '#']);
    let prefix = &rest[..rest.len() - quoted.len()];
    let content = quoted.strip_prefix('"')?;
    let start = prefix.len() + 1;
    if prefix.contains('r') {
        let close = format!("\"{}", "#".repeat(prefix.matches('#').count()));
        let end = content.find(&close).map(|n| start + n + close.len());
        return Some(end.unwrap_or(rest.len()));
    }
    let mut escaped = false;
    for (i, c) in content.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '"' => return Some(start + i + 1),
            _ => {}
        }
    }
    Some(rest.len())
}

/// The length of the character literal at the start of `rest`; `None` for a lifetime.
fn char_len(rest: &str) -> Option<usize> {
    let mut chars = rest.strip_prefix('\'')?.chars();
    let first = chars.next()?;
    if first == '\\' {
        // From after the escaped character, which can be a quote.
        return Some(3 + rest.get(3..)?.find('\'')? + 1);
    }
    (chars.next()? == '\'').then(|| first.len_utf8() + 2)
}

/// `tokens` without the items that only tests compile. An item under
/// `cfg(any(test, feature = "test-helpers"))` stays.
fn without_test_items<'a>(tokens: &[Token<'a>]) -> Vec<Token<'a>> {
    let mut kept = Vec::with_capacity(tokens.len());
    let mut at = 0;
    while at < tokens.len() {
        if is_test_attribute(tokens, at) {
            at = after_item(tokens, at);
        } else {
            kept.push(tokens[at]);
            at += 1;
        }
    }
    kept
}

/// Whether `#[cfg(test)]` or `#[cfg(all(test, …` starts at `at`.
fn is_test_attribute(tokens: &[Token<'_>], at: usize) -> bool {
    let starts: [&[&str]; 2] = [
        &["#", "[", "cfg", "(", "test", ")", "]"],
        &["#", "[", "cfg", "(", "all", "(", "test", ","],
    ];
    starts.iter().any(|start| {
        let mut texts = tokens[at..].iter().map(|t| t.text);
        start.iter().all(|expected| texts.next() == Some(*expected))
    })
}

/// The words that start an item or a statement. A comma doesn't end one, as it does a field, a
/// variant or a match arm.
const ITEM_WORDS: [&str; 15] = [
    "async",
    "const",
    "enum",
    "extern",
    "fn",
    "impl",
    "let",
    "macro_rules",
    "mod",
    "static",
    "struct",
    "trait",
    "type",
    "unsafe",
    "use",
];

/// The index after the item whose attributes start at `at`.
fn after_item(tokens: &[Token<'_>], mut at: usize) -> usize {
    while text(tokens, at) == "#" {
        at = after_group(tokens, at + 1);
    }
    let mut word = at;
    if text(tokens, word) == "pub" {
        word += 1;
        if text(tokens, word) == "(" {
            word = after_group(tokens, word);
        }
    }
    let ends_at_comma = !ITEM_WORDS.contains(&text(tokens, word));
    loop {
        match text(tokens, at) {
            "(" | "[" => at = after_group(tokens, at),
            "{" => return after_group(tokens, at),
            ";" => return at + 1,
            "," if ends_at_comma => return at + 1,
            // The end of what holds the item, or of the file.
            ")" | "]" | "}" | "" => return at,
            _ => at += 1,
        }
    }
}

/// The index after the bracket that closes the one at `at`.
fn after_group(tokens: &[Token<'_>], mut at: usize) -> usize {
    let mut open = 0usize;
    while at < tokens.len() {
        match tokens[at].text {
            "(" | "[" | "{" => open += 1,
            ")" | "]" | "}" => open = open.saturating_sub(1),
            _ => {}
        }
        at += 1;
        if open == 0 {
            break;
        }
    }
    at
}

// ── The check on made-up sources ────────────────────────────────────────────

/// The broken links of the basic modules `a` and `b`, with these `files` and an empty `b.rs`.
fn found_in(files: &[(&str, &str)]) -> Vec<String> {
    broken_links(&["a", "b"], |path| {
        let files = files.iter().chain(&[("b.rs", "")]);
        let mut texts = files.filter(|(p, _)| *p == path).map(|(_, text)| text);
        texts.next().map(|text| text.to_string())
    })
}

/// [`found_in`] with `text` as the file of the module `a`.
fn found_in_a(text: &str) -> Vec<String> {
    found_in(&[("a.rs", text)])
}

#[test]
fn a_link_in_a_use_line_is_found() {
    assert_eq!(
        found_in_a("use crate::b::Fine;\n\nuse crate::queue::Item;\n"),
        ["a.rs:3 uses queue"]
    );
    assert_eq!(found_in_a("use crate::*;\n"), ["a.rs:1 uses *"]);
    assert_eq!(
        found_in_a("use crate::Conductor;\n"),
        ["a.rs:1 uses Conductor"]
    );
}

#[test]
fn a_link_in_a_grouped_use_is_found() {
    assert_eq!(
        found_in_a("use crate::{b::{Fine, queue}, new_id, queue::{Item, Row}, usage};\n"),
        ["a.rs:1 uses queue", "a.rs:1 uses usage"]
    );
    let lines = "\
use crate::{
    b::{
        self, Fine,
    },
    queue::Item as Row,
    workflow::{
        Run,
    },
};
";
    assert_eq!(
        found_in_a(lines),
        ["a.rs:5 uses queue", "a.rs:6 uses workflow"]
    );
}

#[test]
fn a_link_in_a_path_is_found() {
    let text = "\
fn f<'a>(x: &'a Vec<crate::queue::Item>) -> crate::b::Fine {
    let quote = '\"';
    let id = crate::new_id();
    crate::usage::read(x, id, quote)
}
";
    assert_eq!(found_in_a(text), ["a.rs:1 uses queue", "a.rs:4 uses usage"]);
}

#[test]
fn a_super_path_that_reaches_the_crate_root_is_found() {
    assert_eq!(
        found_in_a("use super::queue::Item;\n"),
        ["a.rs:1 uses queue"]
    );
    let child = "use super::super::queue;\nuse super::{super::usage, Fine};\n";
    let inline = "mod inner {\n    use super::super::workflow;\n}\nuse super::notify;\n";
    assert_eq!(
        found_in(&[
            ("a.rs", "mod child;\nmod other;\n"),
            ("a/child.rs", child),
            ("a/other/mod.rs", inline),
        ]),
        ["a/child.rs:1 uses queue", "a/child.rs:2 uses usage"],
        "`super` in `a::other` is `a`, and `super::super` in its inline module is too"
    );
}

#[test]
fn a_link_in_a_string_of_an_attribute_is_found() {
    let text = "\
struct S {
    #[serde(default, deserialize_with = \"crate::queue::read\")]
    x: u8,
    #[serde(with = \"crate::b::fine\")]
    y: u8,
}
";
    assert_eq!(found_in_a(text), ["a.rs:2 uses queue"]);
}

#[test]
fn a_link_after_a_test_item_is_found() {
    let text = "\
#[cfg(test)]
fn only<A, B>(a: A, b: B) {
    crate::notify::send(a, b);
}

struct S {
    #[cfg(test)]
    probe: crate::notify::Probe,
    item: crate::queue::Item,
}

#[cfg(test)]
use crate::notify::{Probe, Sent};
use crate::usage::Usage;

#[cfg(any(test, feature = \"test-helpers\"))]
fn helper() -> crate::workflow::Run {}
";
    assert_eq!(
        found_in_a(text),
        [
            "a.rs:9 uses queue",
            "a.rs:14 uses usage",
            "a.rs:17 uses workflow",
        ]
    );
}

#[test]
fn a_link_in_the_folder_of_db_base_is_found() {
    let files = [
        ("db/mod.rs", "pub mod migrations;\n"),
        ("db/migrations.rs", "use crate::queue::store;\n"),
    ];
    let found = broken_links(&["db_base"], |path| {
        let mut texts = files.iter().filter(|(p, _)| *p == path);
        texts.next().map(|(_, text)| text.to_string())
    });
    assert_eq!(found, ["db/migrations.rs:1 uses queue"]);
}

#[test]
fn a_link_in_a_comment_or_a_plain_string_is_not_found() {
    let text = "\
//! Used by [`crate::queue`].

/// See [`crate::queue::Item`].
// use crate::queue::Item;
/* use crate::queue::Item; /* crate::usage */ crate::notify::send(); */
fn f() -> [&'static str; 3] {
    [
        \"crate::queue::Item \\\" crate::usage\",
        r#\"use \"crate::queue\"\"#,
        \"over two lines
         crate::queue\",
    ]
}
";
    assert_eq!(found_in_a(text), Vec::<String>::new());
}

#[test]
fn a_link_in_a_test_is_not_found() {
    let text = "\
#[cfg(test)]
mod only_tests_load_this;

#[cfg(test)]
#[allow(dead_code)]
mod tests {
    use super::*;
    use crate::queue::Item;

    #[test]
    fn t() {
        crate::usage::read();
    }
}
";
    let files = [
        ("a.rs", text),
        ("a/only_tests_load_this.rs", "use crate::queue::Item;\n"),
    ];
    assert_eq!(found_in(&files), Vec::<String>::new());
}

#[test]
fn a_super_path_inside_the_module_is_not_found() {
    let files = [
        (
            "a.rs",
            "mod child;\n\nmod inner {\n    use super::Fine;\n}\n",
        ),
        (
            "a/child.rs",
            "use super::{self as parent, Fine};\nuse self::x::Y;\n",
        ),
    ];
    assert_eq!(found_in(&files), Vec::<String>::new());
}

#[test]
#[should_panic(expected = "no file for the module a::gone")]
fn a_module_without_a_file_fails() {
    found_in_a("mod gone;\n");
}
