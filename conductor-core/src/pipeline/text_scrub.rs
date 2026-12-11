//! Sentence splitting and the local-path test shared by the squash commit message
//! ([`super::commit_message`]) and the PR description ([`super::pr_body`]), #3708.
//!
//! Both scripts they replaced split a line into sentences after `.`, `!` or `?` followed by a
//! run of whitespace, and drop a sentence that names a machine-local path (#3422). The two
//! differed in small ways that the "same output" rule keeps:
//!
//! - pr-body.sh's jq split (`split("(?<=[.!?])\\s+")`) keeps a trailing empty piece when the
//!   line ends with punctuation and whitespace, so the rejoined line ends in a space; the
//!   squash-merge awk loop stops at the end of the line. [`split_sentences`] returns jq's
//!   pieces and [`awk_sentences`] drops that last empty one.
//! - jq's path prefix class is `[\s(`'"]`; the awk one has no `'`, so a quoted `'/Users/x/'`
//!   survives a squash commit and not a PR body ([`names_local_path`]'s `quote_is_prefix`).
//!
//! Whitespace is Unicode whitespace in both (Oniguruma's `\s` and macOS awk's `[[:space:]]`
//! in a UTF-8 locale both match a no-break space), which is `char::is_whitespace`.

/// A word character as Oniguruma's `\b` and awk's `[[:alnum:]_]` see it.
pub fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_sentence_end(c: char) -> bool {
    matches!(c, '.' | '!' | '?')
}

/// jq's `split("(?<=[.!?])\\s+"; null)` on one line: split after `.`, `!` or `?` followed by
/// whitespace, dropping the whitespace run. A line that ends with such a run yields a trailing
/// empty piece.
pub fn split_sentences(line: &str) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut start = 0;
    let mut prev: Option<char> = None;
    let mut iter = line.char_indices().peekable();
    while let Some((i, c)) = iter.next() {
        if c.is_whitespace() && prev.is_some_and(is_sentence_end) {
            pieces.push(&line[start..i]);
            let mut end = i + c.len_utf8();
            while let Some(&(j, d)) = iter.peek() {
                if !d.is_whitespace() {
                    break;
                }
                end = j + d.len_utf8();
                iter.next();
            }
            start = end;
            prev = None;
            continue;
        }
        prev = Some(c);
    }
    pieces.push(&line[start..]);
    pieces
}

/// The squash-merge awk loop's segments: [`split_sentences`] without a trailing empty piece.
pub fn awk_sentences(line: &str) -> Vec<&str> {
    let mut pieces = split_sentences(line);
    if pieces.len() > 1 && pieces.last().is_some_and(|p| p.is_empty()) {
        pieces.pop();
    }
    pieces
}

/// The per-line sentence scrub both scripts ran: a whitespace-only line becomes an empty
/// line; any other line is split with `split`, loses the sentences `drop` matches and is
/// rejoined with a space. A line left empty stays as an empty line when `keep_emptied` (the
/// PR body) and is dropped otherwise (the squash message).
pub fn scrub_lines<'a>(
    lines: impl IntoIterator<Item = &'a str>,
    split: fn(&str) -> Vec<&str>,
    drop: impl Fn(&str) -> bool,
    keep_emptied: bool,
) -> Vec<String> {
    let mut out = Vec::new();
    for line in lines {
        if line.chars().all(char::is_whitespace) {
            out.push(String::new());
            continue;
        }
        let kept: Vec<&str> = split(line).into_iter().filter(|s| !drop(s)).collect();
        let joined = kept.join(" ");
        if keep_emptied || !joined.is_empty() {
            out.push(joined);
        }
    }
    out
}

/// Whether a sentence names a machine-local path (#3422): a home directory
/// (`/Users/<name>/` or `/home/<name>/` at the start or after whitespace, `(`, a backtick, `"`,
/// and `'` when `quote_is_prefix`), a `.git/worktrees/` path, or a path ending in `PLAN.md`.
/// Kept narrow so `~/.conductor/...` and repo-relative paths survive.
pub fn names_local_path(s: &str, quote_is_prefix: bool) -> bool {
    home_dir(s, quote_is_prefix) || s.contains(".git/worktrees/") || plan_path(s)
}

/// `(^|[\s(`"'])/(Users|home)/[^\s/]+/`.
fn home_dir(s: &str, quote_is_prefix: bool) -> bool {
    let mut prev: Option<char> = None;
    for (i, c) in s.char_indices() {
        if c == '/' {
            let prefix_ok = match prev {
                None => true,
                Some(p) => {
                    p.is_whitespace()
                        || matches!(p, '(' | '`' | '"')
                        || (quote_is_prefix && p == '\'')
                }
            };
            if prefix_ok {
                let rest = &s[i..];
                let after = rest
                    .strip_prefix("/Users/")
                    .or_else(|| rest.strip_prefix("/home/"));
                if let Some(after) = after {
                    let name_len = after
                        .chars()
                        .take_while(|d| !d.is_whitespace() && *d != '/')
                        .map(char::len_utf8)
                        .sum::<usize>();
                    if name_len > 0 && after[name_len..].starts_with('/') {
                        return true;
                    }
                }
            }
        }
        prev = Some(c);
    }
    false
}

/// `/[^\s]*PLAN\.md\b`: a `PLAN.md` not followed by a word character, with a `/` earlier in
/// the same run of non-whitespace.
fn plan_path(s: &str) -> bool {
    let mut from = 0;
    while let Some(off) = s[from..].find("PLAN.md") {
        let at = from + off;
        let end = at + "PLAN.md".len();
        let bounded = s[end..].chars().next().is_none_or(|c| !is_word_char(c));
        if bounded {
            let run_has_slash = s[..at]
                .chars()
                .rev()
                .take_while(|c| !c.is_whitespace())
                .any(|c| c == '/');
            if run_has_slash {
                return true;
            }
        }
        from = at + 1;
    }
    false
}

/// The lines `awk`, `sed` and `grep` read from `text`: split on `\n`, where a final `\n` ends
/// the last line rather than starting an empty one.
pub fn input_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let body = text.strip_suffix('\n').unwrap_or(text);
    body.split('\n').collect()
}

/// Lines printed one per line, then captured by `$(...)`: joined with `\n`, trailing newlines
/// stripped.
pub fn capture<S: AsRef<str>>(lines: &[S]) -> String {
    let mut out = String::new();
    for l in lines {
        out.push_str(l.as_ref());
        out.push('\n');
    }
    out.trim_end_matches('\n').to_string()
}

/// `sed -e '/./,$!d'`: drop the empty lines before the first non-empty one.
pub fn drop_leading_empty<S: AsRef<str>>(lines: &[S]) -> &[S] {
    let first = lines
        .iter()
        .position(|l| !l.as_ref().is_empty())
        .unwrap_or(lines.len());
    &lines[first..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sentences_split_after_punctuation_and_whitespace() {
        assert_eq!(split_sentences("A. B! C? D"), vec!["A.", "B!", "C?", "D"]);
        assert_eq!(split_sentences("No... yes.  "), vec!["No...", "yes.", ""]);
        assert_eq!(awk_sentences("No... yes.  "), vec!["No...", "yes."]);
        assert_eq!(split_sentences("e.g.x and 1.5"), vec!["e.g.x and 1.5"]);
        assert_eq!(split_sentences("Fin.\u{a0}Next"), vec!["Fin.", "Next"]);
        assert_eq!(split_sentences("  lead. x"), vec!["  lead.", "x"]);
    }

    fn is_secret(s: &str) -> bool {
        s.contains("SECRET")
    }

    #[test]
    fn scrub_lines_keeps_or_omits_an_emptied_line() {
        let lines = ["Keep one.", "SECRET a. SECRET b.", "Keep two."];
        for split in [split_sentences, awk_sentences] {
            assert_eq!(
                scrub_lines(lines, split, is_secret, true),
                vec!["Keep one.", "", "Keep two."]
            );
            assert_eq!(
                scrub_lines(lines, split, is_secret, false),
                vec!["Keep one.", "Keep two."]
            );
        }
    }

    #[test]
    fn scrub_lines_blanks_a_whitespace_only_line_in_both_modes() {
        for split in [split_sentences, awk_sentences] {
            for keep in [true, false] {
                assert_eq!(
                    scrub_lines(["a.", "   \t", ""], split, is_secret, keep),
                    vec!["a.", "", ""]
                );
            }
        }
    }

    #[test]
    fn scrub_lines_joins_surviving_sentences_with_one_space() {
        for split in [split_sentences, awk_sentences] {
            assert_eq!(
                scrub_lines(["One.  SECRET two.   Three."], split, is_secret, false),
                vec!["One. Three."]
            );
        }
    }

    #[test]
    fn local_paths_are_narrow() {
        assert!(names_local_path("Plan at /Users/me/r/x.", false));
        assert!(names_local_path("/home/u/x/", false));
        assert!(names_local_path("(/home/u/x/", false));
        assert!(names_local_path("in a/.git/worktrees/b", false));
        assert!(names_local_path("see docs/PLAN.md.", false));
        assert!(names_local_path("Ünïcode /home/é/x/ path", false));
        assert!(!names_local_path("Kept ~/.conductor/a.", false));
        assert!(!names_local_path("x/Users/a/b/ kept.", false));
        assert!(!names_local_path("/Usersfoo/x/", false));
        assert!(!names_local_path("/Users/x", false));
        assert!(!names_local_path("PLAN.mdx at /tmp/PLAN.mdx", false));
        assert!(!names_local_path("/tmp/PLAN.md_x", false));
        assert!(!names_local_path("/tmp/PLAN.mdé", false));
        assert!(!names_local_path("PLAN.md alone", false));
        assert!(!names_local_path("'/Users/q/r' quoted", false));
        assert!(names_local_path("'/Users/q/r' quoted", true));
    }

    #[test]
    fn lines_and_captures_follow_the_shell() {
        assert_eq!(input_lines(""), Vec::<&str>::new());
        assert_eq!(input_lines("\n"), vec![""]);
        assert_eq!(input_lines("a\n\nb"), vec!["a", "", "b"]);
        assert_eq!(capture(&["a", "", ""]), "a");
        assert_eq!(drop_leading_empty(&["", "", " ", "x"]), &[" ", "x"]);
    }
}
