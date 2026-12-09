//! Per-pane `/` search state (#3658).
//!
//! Every searchable pane has its own [`SearchState`], keyed by [`SearchPane`]
//! in `AppState::searches`. List panes filter their rows by the query; the
//! long-text panes (agent activity logs and the event detail modal) find
//! instead: they keep every row and move the cursor between matches.

use std::ops::Range;

/// A pane that has its own `/` search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SearchPane {
    /// Dashboard repos and worktrees list.
    Dashboard,
    /// Repo detail Worktrees pane.
    RepoWorktrees,
    /// Repo detail Tickets pane.
    RepoTickets,
    /// Repo detail PRs pane.
    RepoPrs,
    /// Workflow column Definitions pane.
    WorkflowDefs,
    /// Workflow column Runs pane.
    WorkflowRuns,
    /// A workflow run's Steps pane.
    RunSteps,
    /// Worktree detail Agent Activity log (find).
    AgentLog,
    /// Repo detail Repo Agent log (find).
    RepoAgentLog,
    /// Workflow run detail step Agent Activity (find).
    StepAgentLog,
    /// The event detail modal (find).
    EventDetail,
}

impl SearchPane {
    /// True for the long-text panes, where `/` finds (n/N, highlight)
    /// instead of filtering the rows.
    pub fn is_find(self) -> bool {
        matches!(
            self,
            Self::AgentLog | Self::RepoAgentLog | Self::StepAgentLog | Self::EventDetail
        )
    }
}

/// One pane's search: the query and whether it is being typed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchState {
    /// True while the search bar is open and keys go to the query.
    pub editing: bool,
    pub query: String,
}

impl SearchState {
    /// Open the search bar, keeping any existing query so it can be edited.
    pub fn open(&mut self) {
        self.editing = true;
    }

    pub fn push(&mut self, c: char) {
        self.query.push(c);
    }

    pub fn backspace(&mut self) {
        self.query.pop();
    }

    /// Keep the query and return to navigation. A blank query clears the search.
    pub fn confirm(&mut self) {
        self.editing = false;
        let trimmed = self.query.trim();
        if trimmed.len() != self.query.len() {
            self.query = trimmed.to_string();
        }
    }

    /// Close the search bar and drop the query.
    pub fn clear(&mut self) {
        self.editing = false;
        self.query.clear();
    }

    /// True when a non-blank query is set.
    pub fn is_on(&self) -> bool {
        !self.query.trim().is_empty()
    }

    /// `" (/query)"` for a title when a query is set, else empty.
    pub fn title_suffix(&self) -> String {
        if self.is_on() {
            format!(" (/{})", self.query.trim())
        } else {
            String::new()
        }
    }

    /// The lowercased, trimmed query, or `None` when no search is on.
    pub fn query_lower(&self) -> Option<String> {
        let q = self.query.trim();
        if q.is_empty() {
            None
        } else {
            Some(q.to_lowercase())
        }
    }
}

/// Case-insensitive substring match. `query_lower` must already be lowercase.
pub fn matches(haystack: &str, query_lower: &str) -> bool {
    query_lower.is_empty() || haystack.to_lowercase().contains(query_lower)
}

/// True when any of `fields` matches `query_lower`.
pub fn any_matches<'a>(fields: impl IntoIterator<Item = &'a str>, query_lower: &str) -> bool {
    fields.into_iter().any(|f| matches(f, query_lower))
}

/// Byte ranges in `text` of every case-insensitive, non-overlapping match of
/// `query_lower`, for highlighting. Ranges always fall on char boundaries of
/// `text`, including for text whose lowercase form has a different byte length.
pub fn match_ranges(text: &str, query_lower: &str) -> Vec<Range<usize>> {
    if query_lower.is_empty() {
        return Vec::new();
    }
    if text.is_ascii() && query_lower.is_ascii() {
        return ascii_match_ranges(text, query_lower);
    }
    let query: Vec<char> = query_lower.chars().collect();
    // Lowercase each char of `text` on its own, remembering where it came from,
    // so a match in the lowercased chars maps back onto `text`'s byte offsets.
    let mut lowered: Vec<(char, usize, usize)> = Vec::with_capacity(text.len());
    for (start, ch) in text.char_indices() {
        let end = start + ch.len_utf8();
        for lc in ch.to_lowercase() {
            lowered.push((lc, start, end));
        }
    }
    let mut ranges = Vec::new();
    let mut i = 0;
    while i + query.len() <= lowered.len() {
        if lowered[i..i + query.len()]
            .iter()
            .zip(&query)
            .all(|((c, _, _), q)| c == q)
        {
            let start = lowered[i].1;
            let end = lowered[i + query.len() - 1].2;
            if ranges.last().is_none_or(|r: &Range<usize>| r.end <= start) {
                ranges.push(start..end);
            }
            i += query.len();
        } else {
            i += 1;
        }
    }
    ranges
}

/// `match_ranges` for ASCII text and query: lowercasing is length-preserving, so
/// byte offsets in the lowercased text are offsets in `text`, with no per-char allocation.
fn ascii_match_ranges(text: &str, query_lower: &str) -> Vec<Range<usize>> {
    let hay = text.as_bytes();
    let q = query_lower.as_bytes();
    let mut ranges = Vec::new();
    let mut i = 0;
    while i + q.len() <= hay.len() {
        if hay[i..i + q.len()].eq_ignore_ascii_case(q) {
            ranges.push(i..i + q.len());
            i += q.len();
        } else {
            i += 1;
        }
    }
    ranges
}

/// Find the next row (`forward`) or previous row whose text matches
/// `query_lower`, starting from `from` and wrapping around the list.
///
/// With `include_from` the row at `from` itself is a candidate (used while
/// typing, so the cursor stays on a row that still matches); otherwise the
/// search starts one row away (n / N).
pub fn next_match(
    len: usize,
    from: usize,
    forward: bool,
    include_from: bool,
    query_lower: &str,
    row_text: impl Fn(usize) -> Option<String>,
) -> Option<usize> {
    if len == 0 || query_lower.is_empty() {
        return None;
    }
    let from = from.min(len - 1);
    let first_step = if include_from { 0 } else { 1 };
    for step in first_step..first_step + len {
        let offset = step % len;
        let idx = if forward {
            (from + offset) % len
        } else {
            (from + len - offset) % len
        };
        if let Some(text) = row_text(idx) {
            if matches(&text, query_lower) {
                return Some(idx);
            }
        }
    }
    None
}
