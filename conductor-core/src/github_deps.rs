//! Issue dependencies for GitHub tickets (#3522).
//!
//! Two sources feed the milestone queue's readiness check:
//!
//! 1. GitHub's native `blockedBy` relation, fetched with one batched GraphQL query
//!    per 50 issues.
//! 2. `Depends on` / `Blocked by` clauses in the issue body, where `part k` resolves
//!    through the sibling sub-ticket whose header reads `Part k/M of #U`.
//!
//! This module parses and fetches. Resolving a reference to a ticket row needs the
//! database, so that lives in `tickets::syncer`.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex_lite::Regex;

use crate::error::{ConductorError, Result};
use crate::github::run_gh_with_token;
use crate::tickets::TicketInput;

/// Issues per GraphQL query.
const GRAPHQL_CHUNK: usize = 50;

/// `(owner, repo)` of a GitHub repository.
pub type RepoRef = (String, String);

/// A reference to the issue that blocks another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DepRef {
    /// `#N` (same repo, `repo: None`) or `owner/repo#N`.
    Issue { repo: Option<RepoRef>, number: u64 },
    /// `part k`, resolved through the issue's own [`PartHeader`].
    Part { part: u32 },
}

/// The `Part k/M of #U` header of a sub-ticket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartHeader {
    pub umbrella_repo: Option<RepoRef>,
    pub umbrella: u64,
    pub part: u32,
    pub of: u32,
}

/// Dependencies collected for one GitHub issue, resolved during upsert.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GithubDeps {
    pub header: Option<PartHeader>,
    /// Refs from `Depends on` / `Blocked by` clauses in the body.
    pub body: Vec<DepRef>,
    /// Refs from GitHub's `blockedBy`. `None` means the fetch failed, so the sync keeps
    /// the `github_relation` edges stored before; `Some(vec![])` means there are none.
    pub relation: Option<Vec<DepRef>>,
}

static HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bPart\s+(\d+)\s*/\s*(\d+)\s+of\s+(?:([\w.-]+)/([\w.-]+))?#(\d+)").unwrap()
});
static CLAUSE_START_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Depends on|Blocked by").unwrap());
static ISSUE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:([\w.-]+)/([\w.-]+))?#(\d+)").unwrap());
static PART_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bparts?\s+(\d+)(?:\s*(?:–|—|-|to|and)\s*(\d+))?").unwrap());
/// A parenthesized aside, including one left unclosed because the clause ended inside it.
static PAREN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\([^)]*\)?").unwrap());

/// Remove inline code spans. A run of n backticks opens a span that the next run of exactly
/// n closes; runs of another length inside it are content. A run with no match is literal.
fn strip_code_spans(text: &str) -> String {
    /// The next run of backticks at or after `from`, as `(start, end)`.
    fn next_run(text: &str, from: usize) -> Option<(usize, usize)> {
        let start = from + text[from..].find('`')?;
        let len = text[start..].bytes().take_while(|&b| b == b'`').count();
        Some((start, start + len))
    }

    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    while let Some((start, end)) = next_run(text, pos) {
        let mut close = next_run(text, end);
        while let Some((s, e)) = close {
            if e - s == end - start {
                break;
            }
            close = next_run(text, e);
        }
        match close {
            Some((_, close_end)) => {
                out.push_str(&text[pos..start]);
                pos = close_end;
            }
            None => {
                out.push_str(&text[pos..end]);
                pos = end;
            }
        }
    }
    out.push_str(&text[pos..]);
    out
}

/// Remove fenced code blocks, blockquote lines and inline code spans, so that a ticket
/// quoting `Depends on #N` doesn't create an edge.
fn strip_code_and_quotes(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut fence: Option<&str> = None;
    for line in body.lines() {
        let t = line.trim_start();
        if let Some(marker) = fence {
            if t.starts_with(marker) {
                fence = None;
            }
            continue;
        }
        if t.starts_with("```") {
            fence = Some("```");
            continue;
        }
        if t.starts_with("~~~") {
            fence = Some("~~~");
            continue;
        }
        if t.starts_with('>') {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    strip_code_spans(&out)
}

fn repo_ref(
    owner: Option<regex_lite::Match<'_>>,
    name: Option<regex_lite::Match<'_>>,
) -> Option<RepoRef> {
    match (owner, name) {
        (Some(o), Some(n)) => Some((o.as_str().to_string(), n.as_str().to_string())),
        _ => None,
    }
}

/// The text of a clause: up to the first `;`, newline, or `.` followed by whitespace,
/// closing markdown (`*`, `_`, a backtick, `)` or `]`) or the end of the text. A `.` inside
/// a version or a domain doesn't end it.
fn clause_text(rest: &str) -> &str {
    let bytes = rest.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b';' | b'\n' => return &rest[..i],
            b'.' if bytes.get(i + 1).is_none_or(|n| {
                n.is_ascii_whitespace() || matches!(n, b'*' | b'_' | b'`' | b')' | b']')
            }) =>
            {
                return &rest[..i];
            }
            _ => {}
        }
    }
    rest
}

/// Whether the clause starting at byte `at` sits inside double quotes or parentheses,
/// judged by the text before it on its own line: an unclosed `(`, an odd number of
/// straight `"`, or more `“` than `”`. Scoping to one line means a stray mark earlier in
/// the body can't hide a later real clause.
fn inside_quote_or_paren(text: &str, at: usize) -> bool {
    let line_start = text[..at].rfind('\n').map_or(0, |i| i + 1);
    let (mut parens, mut straight, mut curly_open, mut curly_close) = (0usize, 0usize, 0, 0);
    for ch in text[line_start..at].chars() {
        match ch {
            '(' => parens += 1,
            ')' => parens = parens.saturating_sub(1),
            '"' => straight += 1,
            '\u{201C}' => curly_open += 1,
            '\u{201D}' => curly_close += 1,
            _ => {}
        }
    }
    parens > 0 || straight % 2 == 1 || curly_open > curly_close
}

/// Whether a ref names the umbrella in the ticket's own `Part k/M of #U` header. A bare
/// `#U` always does. `owner/repo#U` does when it names the header's repo, or `own_repo`
/// (the ticket's repo) when the header names none. Repos compare ignoring ASCII case.
fn is_own_umbrella(dep: &DepRef, header: &PartHeader, own_repo: Option<(&str, &str)>) -> bool {
    let DepRef::Issue { repo, number } = dep else {
        return false;
    };
    if *number != header.umbrella {
        return false;
    }
    let Some((owner, name)) = repo else {
        return true;
    };
    header
        .umbrella_repo
        .as_ref()
        .map(|(o, n)| (o.as_str(), n.as_str()))
        .or(own_repo)
        .is_some_and(|(o, n)| o.eq_ignore_ascii_case(owner) && n.eq_ignore_ascii_case(name))
}

/// Parse an issue body into its `Part k/M of #U` header and the refs named by its
/// `Depends on` / `Blocked by` clauses, in first-seen order without duplicates.
///
/// Clauses must start with the capitalised phrase (the sentence-start convention the
/// tickets use), so prose like "depends on whether…" doesn't match. A missed edge in odd
/// prose is preferred to an invented one, because a false edge stalls the queue. For the
/// same reason, a clause inside double quotes or parentheses is example text and is
/// ignored (see `inside_quote_or_paren`).
///
/// A part never depends on its own umbrella, which stays open until every part is done, so
/// a ref to the header's `#U` is dropped (see `is_own_umbrella`).
pub fn parse_body(body: &str) -> (Option<PartHeader>, Vec<DepRef>) {
    parse_body_in(body, None)
}

/// [`parse_body`] for a ticket in `own_repo`, so that the umbrella is also recognised when
/// a clause writes the ticket's own repo in full.
fn parse_body_in(
    body: &str,
    own_repo: Option<(&str, &str)>,
) -> (Option<PartHeader>, Vec<DepRef>) {
    let text = strip_code_and_quotes(body);

    let header = HEADER_RE.captures(&text).and_then(|c| {
        Some(PartHeader {
            umbrella_repo: repo_ref(c.get(3), c.get(4)),
            umbrella: c[5].parse().ok()?,
            part: c[1].parse().ok()?,
            of: c[2].parse().ok()?,
        })
    });
    let part_cap = header.as_ref().map_or(50, |h| h.of.clamp(1, 50));

    let mut refs: Vec<DepRef> = Vec::new();
    let mut push = |r: DepRef| {
        let own_umbrella = header
            .as_ref()
            .is_some_and(|h| is_own_umbrella(&r, h, own_repo));
        if !own_umbrella && !refs.contains(&r) {
            refs.push(r);
        }
    };
    for m in CLAUSE_START_RE.find_iter(&text) {
        if inside_quote_or_paren(&text, m.start()) {
            continue;
        }
        let clause = clause_text(&text[m.end()..]);
        let clause = PAREN_RE.replace_all(clause, "");

        let mut found: Vec<(usize, DepRef)> = Vec::new();
        for c in ISSUE_RE.captures_iter(&clause) {
            if let Ok(number) = c[3].parse::<u64>() {
                found.push((
                    c.get(0).map_or(0, |m| m.start()),
                    DepRef::Issue {
                        repo: repo_ref(c.get(1), c.get(2)),
                        number,
                    },
                ));
            }
        }
        for c in PART_RE.captures_iter(&clause) {
            let at = c.get(0).map_or(0, |m| m.start());
            let Ok(start) = c[1].parse::<u32>() else {
                continue;
            };
            let end = c
                .get(2)
                .and_then(|e| e.as_str().parse::<u32>().ok())
                .filter(|e| *e >= start)
                .unwrap_or(start)
                .min(part_cap.max(start));
            for part in start..=end {
                found.push((at, DepRef::Part { part }));
            }
        }
        found.sort_by_key(|(at, _)| *at);
        for (_, r) in found {
            push(r);
        }
    }
    (header, refs)
}

/// Build one GraphQL query fetching `blockedBy` for each issue number, as aliased
/// `issue(number:)` fields (`i<N>`).
pub fn build_blocked_by_query(owner: &str, repo: &str, numbers: &[u64]) -> String {
    let fields: String = numbers
        .iter()
        .map(|n| {
            format!(
                "i{n}: issue(number:{n}) {{ blockedBy(first:50) {{ pageInfo {{ hasNextPage }} nodes {{ number repository {{ owner {{ login }} name }} }} }} }} "
            )
        })
        .collect();
    format!("query {{ repository(owner:{owner:?}, name:{repo:?}) {{ {fields}}} }}")
}

/// Parse the response to [`build_blocked_by_query`] into blockers per issue number. A
/// issue that is null or lacks `blockedBy.nodes` (a partial response), or whose list has
/// more pages than the query fetched, maps to `None`, so the caller keeps the stored
/// edges instead of treating it as "no blockers". `Some(vec![])` means a present, empty
/// list. A node in the same repo maps to `repo: None`.
pub fn parse_blocked_by_response(
    json: &serde_json::Value,
    owner: &str,
    repo: &str,
    numbers: &[u64],
) -> Result<HashMap<u64, Option<Vec<DepRef>>>> {
    let repo_obj = json
        .pointer("/data/repository")
        .filter(|v| v.is_object())
        .ok_or_else(|| {
            let detail = json
                .get("errors")
                .map(|e| e.to_string())
                .unwrap_or_else(|| "no data.repository".to_string());
            ConductorError::TicketSync(format!("GraphQL blockedBy response: {detail}"))
        })?;
    let errors = json
        .get("errors")
        .filter(|e| e.as_array().is_none_or(|a| !a.is_empty()))
        .map(|e| e.to_string());
    let mut out = HashMap::new();
    for &n in numbers {
        let blocked_by = repo_obj
            .get(format!("i{n}"))
            .and_then(|i| i.get("blockedBy"));
        let Some(nodes) = blocked_by
            .and_then(|b| b.get("nodes"))
            .and_then(|v| v.as_array())
        else {
            tracing::warn!(
                "no blockedBy data for {owner}/{repo}#{n} in the GraphQL response; keeping stored relation edges{}",
                errors
                    .as_deref()
                    .map(|e| format!(": {e}"))
                    .unwrap_or_default()
            );
            out.insert(n, None);
            continue;
        };
        if blocked_by
            .and_then(|b| b.pointer("/pageInfo/hasNextPage"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            tracing::warn!(
                "{owner}/{repo}#{n} has more than 50 blockers; keeping stored relation edges"
            );
            out.insert(n, None);
            continue;
        }
        let refs = nodes
            .iter()
            .filter_map(|node| {
                let number = node.get("number")?.as_u64()?;
                let n_owner = node
                    .pointer("/repository/owner/login")
                    .and_then(|v| v.as_str());
                let n_repo = node.pointer("/repository/name").and_then(|v| v.as_str());
                let repo_ref = match (n_owner, n_repo) {
                    (Some(o), Some(r))
                        if !(o.eq_ignore_ascii_case(owner) && r.eq_ignore_ascii_case(repo)) =>
                    {
                        Some((o.to_string(), r.to_string()))
                    }
                    _ => None,
                };
                Some(DepRef::Issue {
                    repo: repo_ref,
                    number,
                })
            })
            .collect();
        out.insert(n, Some(refs));
    }
    Ok(out)
}

/// Fetch the `blockedBy` relation for `numbers`, 50 issues per `gh api graphql` call. A
/// failed chunk logs a warning and yields `None` for its issues; ticket sync never fails
/// because of it.
pub fn fetch_blocked_by(
    owner: &str,
    repo: &str,
    numbers: &[u64],
    token: Option<&str>,
) -> HashMap<u64, Option<Vec<DepRef>>> {
    let mut out = HashMap::new();
    for chunk in numbers.chunks(GRAPHQL_CHUNK) {
        let query = build_blocked_by_query(owner, repo, chunk);
        let result = run_gh_with_token(&["api", "graphql", "-f", &format!("query={query}")], token)
            .and_then(|output| {
                serde_json::from_slice::<serde_json::Value>(&output.stdout).map_err(|e| {
                    ConductorError::TicketSync(format!("failed to parse GraphQL output: {e}"))
                })
            })
            .and_then(|json| parse_blocked_by_response(&json, owner, repo, chunk));
        match result {
            Ok(map) => out.extend(map),
            Err(e) => {
                tracing::warn!(
                    "could not fetch blockedBy for {owner}/{repo} ({} issues); keeping stored relation edges: {e}",
                    chunk.len()
                );
                out.extend(chunk.iter().map(|n| (*n, None)));
            }
        }
    }
    out
}

/// Parse every ticket's body, fetch the relation in one batch, and set
/// `github_deps` on each ticket.
pub fn attach_github_deps(
    owner: &str,
    repo: &str,
    tickets: &mut [TicketInput],
    token: Option<&str>,
) {
    let numbers: Vec<u64> = tickets
        .iter()
        .filter_map(|t| t.source_id.parse().ok())
        .collect();
    if numbers.is_empty() {
        return;
    }
    let mut relations = fetch_blocked_by(owner, repo, &numbers, token);
    for t in tickets.iter_mut() {
        let Ok(n) = t.source_id.parse::<u64>() else {
            continue;
        };
        let (header, body) = parse_body_in(&t.body, Some((owner, repo)));
        t.github_deps = Some(GithubDeps {
            header,
            body,
            relation: relations.remove(&n).flatten(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issue(n: u64) -> DepRef {
        DepRef::Issue {
            repo: None,
            number: n,
        }
    }
    fn part(k: u32) -> DepRef {
        DepRef::Part { part: k }
    }

    #[test]
    fn real_bodies_of_the_queue_tickets() {
        let b3494 = "Part 1/4 of #3146 (design: https://github.com/devinrosen/conductor-ai/issues/3146, rfc).";
        let (h, refs) = parse_body(b3494);
        let h = h.unwrap();
        assert_eq!(
            (h.part, h.of, h.umbrella, h.umbrella_repo),
            (1, 4, 3146, None)
        );
        assert!(refs.is_empty());

        let b3495 = "Part 2/4 of #3146 (design: x). Depends on part 1; uses the admission check (#3491) when it exists.";
        let (h, refs) = parse_body(b3495);
        assert_eq!(h.unwrap().part, 2);
        assert_eq!(refs, vec![part(1)]);

        let b3496 = "Part 3/4 of #3146 (x). Depends on part 2, and on #3480 (v&m waits for running checks).";
        assert_eq!(parse_body(b3496).1, vec![part(2), issue(3480)]);

        let b3497 =
            "Part 4/4 of #3146 (x). Depends on parts 1–2; uses #3492 for usage-limit failures.";
        assert_eq!(parse_body(b3497).1, vec![part(1), part(2)]);
    }

    #[test]
    fn blocked_by_and_cross_repo() {
        assert_eq!(parse_body("Blocked by #12").1, vec![issue(12)]);
        assert_eq!(
            parse_body("Depends on owner/repo#7").1,
            vec![DepRef::Issue {
                repo: Some(("owner".into(), "repo".into())),
                number: 7
            }]
        );
    }

    #[test]
    fn part_ranges() {
        assert_eq!(
            parse_body("Depends on parts 1-3").1,
            vec![part(1), part(2), part(3)]
        );
        assert_eq!(parse_body("Depends on parts 1–2").1, vec![part(1), part(2)]);
        // A typo can't expand into a huge range.
        let (_, refs) = parse_body("Part 2/4 of #1. Depends on parts 1-999");
        assert_eq!(refs.len(), 4);
    }

    #[test]
    fn part_without_header_still_parses() {
        let (h, refs) = parse_body("Depends on part 1");
        assert!(h.is_none());
        assert_eq!(refs, vec![part(1)]);
    }

    #[test]
    fn code_quotes_prose_and_parentheticals_are_ignored() {
        assert!(parse_body("Use `Depends on #9` in the body").1.is_empty());
        assert!(parse_body("```\nDepends on #9\n```\n").1.is_empty());
        assert!(parse_body("> Depends on #9\n").1.is_empty());
        assert!(parse_body("it depends on #9 somehow").1.is_empty());
        assert_eq!(parse_body("Depends on #1 (see #2)").1, vec![issue(1)]);
        assert_eq!(parse_body("Depends on #1; uses #3491").1, vec![issue(1)]);
        assert_eq!(parse_body("Depends on #1 and #1").1, vec![issue(1)]);
    }

    #[test]
    fn quoted_or_parenthesized_example_clauses_are_ignored() {
        let several =
            "Several blockers: \"Blocked by #90 and #88\", each a link when it is queued.";
        let root = "- **Where the queue collapses blockers to the one at the root** (\"Blocked by #412, which needs you\"), the link opens that root item.";
        assert!(parse_body(several).1.is_empty());
        assert!(parse_body(root).1.is_empty());
        assert!(
            parse_body("Several blockers: \u{201C}Blocked by #90 and #88\u{201D}.")
                .1
                .is_empty()
        );
        assert!(parse_body("See the note (Blocked by #5).").1.is_empty());
        assert!(parse_body(&format!("{several}\n{root}\n")).1.is_empty());

        // Balanced marks, or a stray mark on an earlier line, don't hide a real clause.
        assert_eq!(
            parse_body("Some \"quoted\" text. Blocked by #7").1,
            vec![issue(7)]
        );
        assert_eq!(
            parse_body("Line with a stray \" quote\nBlocked by #8").1,
            vec![issue(8)]
        );
        assert_eq!(
            parse_body("Part 2/4 of #1 (x). Depends on part 1").1,
            vec![part(1)]
        );
    }

    fn repo_issue(owner: &str, repo: &str, n: u64) -> DepRef {
        DepRef::Issue {
            repo: Some((owner.into(), repo.into())),
            number: n,
        }
    }

    #[test]
    fn clause_ends_at_a_period_before_closing_markdown() {
        let (h, refs) = parse_body("**Depends on #4018.** **Part 3/5 of #3915.** Adds code");
        let h = h.unwrap();
        assert_eq!((h.part, h.of, h.umbrella), (3, 5, 3915));
        assert_eq!(refs, vec![issue(4018)]);

        for body in [
            "_Depends on #12._ Part 2/3 of #10.",
            "Depends on #12.) More text #13",
            "Depends on #12.] More text #13",
            "Depends on #12.` More text #13",
            // The later ref isn't an umbrella, so only the clause's end keeps it out.
            "**Depends on #12.** **See #13.**",
            "Depends on #12.",
            "Depends on #12.**",
            "Depends on #12",
        ] {
            assert_eq!(parse_body(body).1, vec![issue(12)], "{body}");
        }
    }

    #[test]
    fn period_inside_a_version_does_not_end_a_clause() {
        let body = "Depends on #12, and on runkon 0.19.0-alpha being published";
        assert_eq!(parse_body(body).1, vec![issue(12)]);
        assert_eq!(
            parse_body(&format!("{body}, and owner/repo#5")).1,
            vec![issue(12), repo_issue("owner", "repo", 5)]
        );
    }

    #[test]
    fn aside_cut_off_by_the_clause_end_is_ignored() {
        assert_eq!(
            parse_body("Depends on #1 (see #2.) and more").1,
            vec![issue(1)]
        );
    }

    #[test]
    fn own_umbrella_is_never_a_blocker() {
        assert!(parse_body("Depends on #10. Part 2/3 of #10.").1.is_empty());
        assert_eq!(
            parse_body("Depends on #10 and #11. Part 2/3 of #10.").1,
            vec![issue(11)]
        );
        assert!(parse_body("Depends on O/R#10. Part 2/3 of o/r#10.")
            .1
            .is_empty());

        // The same number in another repo is a different issue.
        let other = "Depends on other/lib#10. Part 2/3 of #10.";
        let kept = vec![repo_issue("other", "lib", 10)];
        assert_eq!(parse_body(other).1, kept);
        assert_eq!(parse_body_in(other, Some(("owner", "repo"))).1, kept);

        // The ticket's own repo, written in full.
        let full = "Depends on owner/repo#10. Part 2/3 of #10.";
        assert!(parse_body_in(full, Some(("Owner", "repo"))).1.is_empty());
    }

    #[test]
    fn code_spans_of_any_fence_length_are_ignored() {
        assert!(parse_body("Use ``Depends on #7`` here").1.is_empty());
        assert!(parse_body("Use ``a ` Depends on #7`` here").1.is_empty());
        assert!(parse_body("Use ```Depends on #7``` here").1.is_empty());
        assert_eq!(
            parse_body("Use ``é ` Depends on #7`` here. Depends on #8").1,
            vec![issue(8)]
        );
        // An unmatched run is literal text.
        assert_eq!(
            parse_body("A stray `` mark and `code`. Depends on #8").1,
            vec![issue(8)]
        );
    }

    #[test]
    fn query_builder() {
        let q = build_blocked_by_query("o", "r", &[1, 22]);
        assert!(q.starts_with("query { repository(owner:\"o\", name:\"r\") {"));
        assert!(q.contains("i1: issue(number:1) { blockedBy(first:50)"));
        assert!(q.contains("i22: issue(number:22)"));
    }

    #[test]
    fn response_parser() {
        let json = serde_json::json!({"data": {"repository": {
            "i1": {"blockedBy": {"nodes": [
                {"number": 5, "repository": {"owner": {"login": "O"}, "name": "R"}},
                {"number": 6, "repository": {"owner": {"login": "x"}, "name": "y"}}
            ]}},
            "i2": null,
            "i3": {}
        }}});
        let m = parse_blocked_by_response(&json, "o", "r", &[1, 2, 3]).unwrap();
        assert_eq!(
            m[&1],
            Some(vec![
                issue(5),
                DepRef::Issue {
                    repo: Some(("x".into(), "y".into())),
                    number: 6
                }
            ])
        );
        assert_eq!(m[&2], None, "null issue keeps stored edges");
        assert_eq!(m[&3], None, "missing blockedBy keeps stored edges");
        assert!(
            parse_blocked_by_response(&serde_json::json!({"errors": []}), "o", "r", &[1]).is_err()
        );
    }

    #[test]
    fn response_parser_empty_and_paged_lists() {
        let json = serde_json::json!({"data": {"repository": {
            "i1": {"blockedBy": {"pageInfo": {"hasNextPage": false}, "nodes": []}},
            "i2": {"blockedBy": {"pageInfo": {"hasNextPage": true}, "nodes": [
                {"number": 5, "repository": {"owner": {"login": "o"}, "name": "r"}}
            ]}}
        }}, "errors": [{"message": "partial"}]});
        let m = parse_blocked_by_response(&json, "o", "r", &[1, 2, 3]).unwrap();
        assert_eq!(m[&1], Some(vec![]), "present empty list means no blockers");
        assert_eq!(m[&2], None, "a second page keeps stored edges");
        assert_eq!(m[&3], None, "an absent issue keeps stored edges");
    }

    /// A `gh` that exits non-zero (stubbed on PATH, no network) must yield `None` for every
    /// issue in the chunk, which makes the syncer keep the stored `github_relation` edges
    /// (see `github_deps_upsert` in tickets/tests.rs).
    #[test]
    #[cfg(unix)]
    fn failing_gh_keeps_stored_edges() {
        use std::os::unix::fs::PermissionsExt;
        static PATH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = PATH_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let dir = tempfile::tempdir().unwrap();
        let gh = dir.path().join("gh");
        std::fs::write(&gh, "#!/bin/sh\necho 'HTTP 502 from stub' >&2\nexit 1\n").unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();

        let old_path = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![dir.path().to_path_buf()];
        paths.extend(std::env::split_paths(&old_path));
        std::env::set_var("PATH", std::env::join_paths(paths).unwrap());
        let out = fetch_blocked_by("o", "r", &[1, 2, 3], None);
        std::env::set_var("PATH", old_path);

        assert_eq!(out.len(), 3);
        assert!(out.values().all(|v| v.is_none()), "{out:?}");
    }
}
