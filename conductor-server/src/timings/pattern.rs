//! Who asks, from which page, and what they ask again: the request pattern of the apps.
//!
//! Clients name themselves in standard headers (RFC 9110): the first product of `User-Agent`
//! (`ConductorMac/1.4`, `curl/8.5.0`) is the client, and a `Referer` of `conductor://<page>/…`
//! names the page, of which only the first part counts. Any client can send anything, so a value
//! is cut to [`MAX_CHARS`] and kept to plain characters, and only so many different ones are kept.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

/// The longest client or page kept, in characters.
pub const MAX_CHARS: usize = 64;
/// The most different clients kept; a further one counts as [`OTHER`].
pub const MAX_CLIENTS: usize = 50;
/// The most different pages kept; a further one counts as [`OTHER`].
pub const MAX_PAGES: usize = 100;
/// The client of a request without a `User-Agent`.
pub const UNKNOWN: &str = "unknown";
/// A client or page past the limit.
pub const OTHER: &str = "other";
/// The same client asking for the same path again within this time is a repeat.
pub const REPEAT_WINDOW: Duration = Duration::from_secs(5);
/// The most `(client, path)` pairs remembered for repeats.
pub const MAX_RECENT: usize = 2048;
/// The longest path, with its query, remembered for repeats.
pub const MAX_PATH_CHARS: usize = 256;
/// The most repeated paths named per client and route.
pub const MAX_REPEAT_PATHS: usize = 5;

/// `value` cut to [`MAX_CHARS`] characters, with every character other than an ASCII letter or
/// digit, `-`, `.`, `_` or `/` replaced by `_`. Cut first, so a long value can't grow.
pub fn clean(value: &str) -> String {
    value
        .chars()
        .take(MAX_CHARS)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '/') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The client a `User-Agent` names: its first product, cleaned. [`UNKNOWN`] without one.
pub fn client_from(user_agent: Option<&str>) -> String {
    let first = user_agent
        .and_then(|ua| ua.split_whitespace().next())
        .unwrap_or("");
    if first.is_empty() {
        return UNKNOWN.to_string();
    }
    clean(first)
}

/// The page a `Referer` names: the first part after `conductor://`, cleaned. `None` without a
/// `Referer`, for any other address, and for `conductor://` with no page.
pub fn page_from(referer: Option<&str>) -> Option<String> {
    const SCHEME: &str = "conductor://";
    let referer = referer?.trim();
    let head = referer.get(..SCHEME.len())?;
    if !head.eq_ignore_ascii_case(SCHEME) {
        return None;
    }
    let rest = &referer[SCHEME.len()..];
    let page = rest.split(['/', '?', '#']).next().unwrap_or("");
    if page.is_empty() {
        return None;
    }
    Some(clean(page))
}

/// The names kept of one kind, up to a limit.
#[derive(Debug)]
pub struct Names {
    kept: HashSet<String>,
    limit: usize,
}

impl Names {
    pub fn new(limit: usize) -> Self {
        Self {
            kept: HashSet::new(),
            limit,
        }
    }

    /// `name` if it is kept or there is room for it, else [`OTHER`].
    pub fn admit(&mut self, name: String) -> String {
        if self.kept.contains(&name) {
            return name;
        }
        if self.kept.len() < self.limit {
            self.kept.insert(name.clone());
            return name;
        }
        OTHER.to_string()
    }
}

/// The repeats of one client on one route.
#[derive(Debug, Clone, Default)]
pub struct RepeatStats {
    pub count: u64,
    /// Up to [`MAX_REPEAT_PATHS`] of the paths asked for again, and how often.
    pub paths: BTreeMap<String, u64>,
}

/// When each client last asked for each path, bounded.
#[derive(Debug, Default)]
pub struct Recent {
    seen: HashMap<(String, String), Instant>,
}

impl Recent {
    /// Note that `client` asks for `path` at `now`; true when it asked within [`REPEAT_WINDOW`].
    pub fn note(&mut self, client: &str, path: &str, now: Instant) -> bool {
        let key = (client.to_string(), path.to_string());
        if !self.seen.contains_key(&key) && self.seen.len() >= MAX_RECENT {
            self.seen
                .retain(|_, at| now.saturating_duration_since(*at) < REPEAT_WINDOW);
            if self.seen.len() >= MAX_RECENT {
                if let Some(oldest) = self
                    .seen
                    .iter()
                    .min_by_key(|(_, at)| **at)
                    .map(|(k, _)| k.clone())
                {
                    self.seen.remove(&oldest);
                }
            }
        }
        let before = self.seen.insert(key, now);
        before.is_some_and(|at| now.saturating_duration_since(at) < REPEAT_WINDOW)
    }

    pub fn len(&self) -> usize {
        self.seen.len()
    }

    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }
}

/// The key of a count: client, page (none when no page asked), route.
pub type PatternKey = (String, Option<String>, String);

/// The request pattern since the server started.
#[derive(Debug)]
pub struct Pattern {
    clients: Names,
    pages: Names,
    pub counts: BTreeMap<PatternKey, u64>,
    recent: Recent,
    pub repeats: BTreeMap<(String, String), RepeatStats>,
}

impl Default for Pattern {
    fn default() -> Self {
        Self {
            clients: Names::new(MAX_CLIENTS),
            pages: Names::new(MAX_PAGES),
            counts: BTreeMap::new(),
            recent: Recent::default(),
            repeats: BTreeMap::new(),
        }
    }
}

impl Pattern {
    /// Count a request of `client` from `page` to `route` (a template) for `path` (with its
    /// query) at `now`. Returns the client and page as counted, [`OTHER`] past the limits.
    pub fn note(
        &mut self,
        client: String,
        page: Option<String>,
        route: &str,
        path: &str,
        now: Instant,
    ) -> (String, Option<String>) {
        let client = self.clients.admit(client);
        let page = page.map(|p| self.pages.admit(p));
        *self
            .counts
            .entry((client.clone(), page.clone(), route.to_string()))
            .or_default() += 1;
        let path: String = path.chars().take(MAX_PATH_CHARS).collect();
        if self.recent.note(&client, &path, now) {
            let stats = self
                .repeats
                .entry((client.clone(), route.to_string()))
                .or_default();
            stats.count += 1;
            if let Some(n) = stats.paths.get_mut(&path) {
                *n += 1;
            } else if stats.paths.len() < MAX_REPEAT_PATHS {
                stats.paths.insert(path, 1);
            }
        }
        (client, page)
    }

    #[cfg(test)]
    pub fn recent_len(&self) -> usize {
        self.recent.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_headers_give_client_and_page() {
        assert_eq!(
            client_from(Some("ConductorMac/1.4 (Macintosh; macOS 15)")),
            "ConductorMac/1.4"
        );
        assert_eq!(client_from(Some("curl/8.5.0")), "curl/8.5.0");
        assert_eq!(page_from(Some("conductor://now")), Some("now".into()));
        assert_eq!(
            page_from(Some("CONDUCTOR://history")),
            Some("history".into())
        );
    }

    #[test]
    fn no_headers_give_unknown_and_no_page() {
        assert_eq!(client_from(None), UNKNOWN);
        assert_eq!(client_from(Some("")), UNKNOWN);
        assert_eq!(client_from(Some("   ")), UNKNOWN);
        assert_eq!(page_from(None), None);
        assert_eq!(page_from(Some("")), None);
        assert_eq!(page_from(Some("conductor://")), None);
        assert_eq!(page_from(Some("conductor:///run")), None);
    }

    #[test]
    fn a_web_referer_is_no_page() {
        assert_eq!(page_from(Some("https://example.com/x")), None);
        assert_eq!(page_from(Some("http://localhost:3000/now")), None);
        assert_eq!(page_from(Some("garbage")), None);
        assert_eq!(page_from(Some("conductor:now")), None);
    }

    #[test]
    fn only_the_first_part_of_a_referer_counts() {
        assert_eq!(
            page_from(Some("conductor://history/run/01ABC?x=1")),
            Some("history".into())
        );
        assert_eq!(page_from(Some("conductor://now?tab=2")), Some("now".into()));
        assert_eq!(
            page_from(Some("conductor://queue#top")),
            Some("queue".into())
        );
    }

    #[test]
    fn a_long_value_is_cut() {
        let long = "a".repeat(200);
        assert_eq!(client_from(Some(&long)).len(), MAX_CHARS);
        let page = page_from(Some(&format!("conductor://{long}"))).unwrap();
        assert_eq!(page.len(), MAX_CHARS);
        // Many-byte characters are cut by character, then replaced, so it can't grow.
        let wide = "é".repeat(200);
        assert_eq!(clean(&wide), "_".repeat(MAX_CHARS));
    }

    #[test]
    fn odd_characters_become_underscores() {
        assert_eq!(client_from(Some("Ev!l<App>/1;x")), "Ev_l_App_/1_x");
        assert_eq!(client_from(Some("ünïcode/1")), "_n_code/1");
        assert_eq!(
            page_from(Some("conductor://now%20later")),
            Some("now_20later".into())
        );
        assert_eq!(clean("a-b.c_d/e"), "a-b.c_d/e");
    }

    #[test]
    fn clients_and_pages_past_the_limits_are_other() {
        let mut p = Pattern::default();
        let now = Instant::now();
        for i in 0..MAX_CLIENTS {
            let (c, _) = p.note(format!("c{i}"), None, "/r", "/r", now);
            assert_eq!(c, format!("c{i}"));
        }
        let (c, _) = p.note("one-more".into(), None, "/r", "/r", now);
        assert_eq!(c, OTHER);
        // A kept one still counts under its own name.
        assert_eq!(p.note("c0".into(), None, "/r", "/x", now).0, "c0");

        let mut p = Pattern::default();
        for i in 0..MAX_PAGES {
            let (_, page) = p.note("app".into(), Some(format!("p{i}")), "/r", "/r", now);
            assert_eq!(page, Some(format!("p{i}")));
        }
        let (_, page) = p.note("app".into(), Some("extra".into()), "/r", "/r", now);
        assert_eq!(page.as_deref(), Some(OTHER));
    }

    #[test]
    fn counts_split_by_client_page_and_route() {
        let mut p = Pattern::default();
        let now = Instant::now();
        p.note("app/1".into(), Some("now".into()), "/a", "/a", now);
        p.note("app/1".into(), Some("now".into()), "/a", "/a?x", now);
        p.note("app/1".into(), None, "/a", "/a", now);
        p.note("curl/8".into(), None, "/b", "/b", now);
        assert_eq!(
            p.counts[&("app/1".into(), Some("now".into()), "/a".into())],
            2
        );
        assert_eq!(p.counts[&("app/1".into(), None, "/a".into())], 1);
        assert_eq!(p.counts[&("curl/8".into(), None, "/b".into())], 1);
    }

    #[test]
    fn a_repeat_is_the_same_client_and_path_within_five_seconds() {
        let mut p = Pattern::default();
        let t0 = Instant::now();
        let route = "/api/workflows/runs/{id}";
        p.note("app".into(), None, route, "/api/workflows/runs/A", t0);
        // Another client, and another path, are no repeat.
        p.note("other-app".into(), None, route, "/api/workflows/runs/A", t0);
        p.note("app".into(), None, route, "/api/workflows/runs/B", t0);
        assert!(p.repeats.is_empty());
        p.note(
            "app".into(),
            None,
            route,
            "/api/workflows/runs/A",
            t0 + Duration::from_secs(4),
        );
        let stats = &p.repeats[&("app".to_string(), route.to_string())];
        assert_eq!(stats.count, 1);
        assert_eq!(stats.paths["/api/workflows/runs/A"], 1);
        // Five seconds after the last time is no repeat.
        p.note(
            "app".into(),
            None,
            route,
            "/api/workflows/runs/A",
            t0 + Duration::from_secs(9),
        );
        assert_eq!(p.repeats[&("app".to_string(), route.to_string())].count, 1);
    }

    #[test]
    fn the_paths_remembered_for_repeats_are_bounded() {
        let mut p = Pattern::default();
        let t0 = Instant::now();
        for i in 0..MAX_RECENT + 100 {
            p.note("app".into(), None, "/r/{id}", &format!("/r/{i}"), t0);
        }
        assert_eq!(p.recent_len(), MAX_RECENT);
        // After the window, the old ones are dropped to make room.
        p.note("app".into(), None, "/r/{id}", "/r/new", t0 + REPEAT_WINDOW);
        assert_eq!(p.recent_len(), 1);
    }

    #[test]
    fn the_named_repeat_paths_are_bounded() {
        let mut p = Pattern::default();
        let t0 = Instant::now();
        for i in 0..MAX_REPEAT_PATHS + 3 {
            let path = format!("/r/{i}");
            p.note("app".into(), None, "/r/{id}", &path, t0);
            p.note("app".into(), None, "/r/{id}", &path, t0);
        }
        let stats = &p.repeats[&("app".to_string(), "/r/{id}".to_string())];
        assert_eq!(stats.count, (MAX_REPEAT_PATHS + 3) as u64);
        assert_eq!(stats.paths.len(), MAX_REPEAT_PATHS);
    }
}
