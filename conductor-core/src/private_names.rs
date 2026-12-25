//! Names of private registered repos, and the check that keeps them out of text posted to a
//! public repo (#4176, `docs/private-names.md`).
//!
//! A registered repo counts as private when `gh` says so, or when its visibility can't be read
//! ([`RepoVisibility::Unknown`]). Its *names* are:
//!
//! - its slug;
//! - its GitHub `owner/name`;
//! - `github.com/owner/name`, which covers links to its issues and PRs;
//! - its owner, when every registered repo of that owner is private (or unknown);
//! - each `[repos.<slug>] ticket_prefixes` entry, matched only as `PREFIX-<digits>`.
//!
//! Before a write to a repo that is public, or whose visibility is unknown, the text is searched
//! for those names (case-insensitive, whole words only) and the write is refused when any is
//! found. A write to a private repo is never checked. Nothing is rewritten.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Utc};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::repo::{Repo, RepoManager};

/// How long a cached visibility is used before `gh` is asked again.
pub const VISIBILITY_TTL_HOURS: i64 = 24;

/// How long a failed lookup (`gh` couldn't say) is remembered before `gh` is asked again, so an
/// offline or unauthenticated machine doesn't spawn `gh` for every repo on every check.
pub const VISIBILITY_FAILURE_TTL_MINUTES: i64 = 60;

/// The name of the visibility cache file under [`crate::config::cache_dir`].
pub const VISIBILITY_CACHE_FILE: &str = "repo-visibility.json";

/// A GitHub repo's visibility as far as conductor knows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoVisibility {
    Public,
    Private,
    /// `gh` couldn't say (not installed, not authenticated, no access, offline, or not a GitHub
    /// repo). Its names count as private; as a target it is checked like a public repo.
    Unknown,
}

impl RepoVisibility {
    /// Whether the repo's names are kept out of public text: private or unknown.
    pub fn names_are_private(self) -> bool {
        self != RepoVisibility::Public
    }
}

/// Where visibilities come from: `gh` behind a file cache ([`GhVisibility`]), or a fake in tests.
pub trait VisibilitySource {
    fn visibility(&self, owner: &str, name: &str) -> RepoVisibility;

    /// Read the visibility afresh and remember it. A source with nothing to refresh just reads.
    fn refresh(&self, owner: &str, name: &str) -> RepoVisibility {
        self.visibility(owner, name)
    }
}

/// One cached visibility.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheEntry {
    private: bool,
    /// `gh` couldn't say; `private` is meaningless and the entry expires after
    /// [`VISIBILITY_FAILURE_TTL_MINUTES`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unknown: bool,
    checked_at: String,
}

impl CacheEntry {
    fn visibility(&self) -> RepoVisibility {
        match (self.unknown, self.private) {
            (true, _) => RepoVisibility::Unknown,
            (false, true) => RepoVisibility::Private,
            (false, false) => RepoVisibility::Public,
        }
    }
}

type CacheMap = BTreeMap<String, CacheEntry>;

/// The fetch behind [`GhVisibility`]: `Some(private)`, or `None` when `gh` couldn't say.
type Fetch = Box<dyn Fn(&str, &str) -> Option<bool>>;

/// Visibilities from `gh api repos/<owner>/<name> --jq .private`, cached in a JSON file keyed by
/// lowercase `owner/name`. An entry older than [`VISIBILITY_TTL_HOURS`] is fetched again. A
/// failed fetch gives [`RepoVisibility::Unknown`] and is cached for
/// [`VISIBILITY_FAILURE_TTL_MINUTES`] only.
pub struct GhVisibility {
    cache_path: PathBuf,
    fetch: Fetch,
    ttl: Duration,
    failure_ttl: Duration,
    /// The cache file, read once per instance.
    file: RefCell<Option<CacheMap>>,
    /// Visibilities already read in this process, so one check asks `gh` once per repo.
    seen: RefCell<HashMap<String, RepoVisibility>>,
    /// The clock the cache's entries are stamped and aged with.
    clock: fn() -> DateTime<Utc>,
}

impl GhVisibility {
    /// `gh` behind the cache file at `cache_path`.
    pub fn new(cache_path: PathBuf) -> Self {
        Self::with_fetch(cache_path, Box::new(gh_fetch_private))
    }

    /// `gh` behind the cache file in conductor's cache directory.
    pub fn default_cache() -> Self {
        Self::new(crate::config::cache_dir().join(VISIBILITY_CACHE_FILE))
    }

    /// A cache in front of another fetch (tests).
    pub fn with_fetch(cache_path: PathBuf, fetch: Fetch) -> Self {
        Self {
            cache_path,
            fetch,
            ttl: Duration::hours(VISIBILITY_TTL_HOURS),
            failure_ttl: Duration::minutes(VISIBILITY_FAILURE_TTL_MINUTES),
            file: RefCell::new(None),
            seen: RefCell::new(HashMap::new()),
            clock: Utc::now,
        }
    }

    /// This cache with the clock `clock` (tests).
    pub fn with_clock(self, clock: fn() -> DateTime<Utc>) -> Self {
        Self { clock, ..self }
    }

    /// Fetch the visibility now, ignoring the cache, and cache the result. A failure is cached
    /// too, briefly.
    pub fn refresh(&self, owner: &str, name: &str) -> RepoVisibility {
        let key = cache_key(owner, name);
        let (private, unknown) = match (self.fetch)(owner, name) {
            Some(private) => (private, false),
            None => (false, true),
        };
        let entry = CacheEntry {
            private,
            unknown,
            checked_at: (self.clock)().to_rfc3339(),
        };
        let vis = entry.visibility();
        // Best effort: a cache that can't be written only costs another fetch.
        let _ = self.store(&key, entry);
        self.seen.borrow_mut().insert(key, vis);
        vis
    }

    fn cached(&self, key: &str) -> Option<RepoVisibility> {
        let mut file = self.file.borrow_mut();
        let map = file.get_or_insert_with(|| read_cache(&self.cache_path));
        let entry = map.get(key)?;
        let checked = DateTime::parse_from_rfc3339(&entry.checked_at).ok()?;
        let ttl = if entry.unknown {
            self.failure_ttl
        } else {
            self.ttl
        };
        if (self.clock)().signed_duration_since(checked.with_timezone(&Utc)) > ttl {
            return None;
        }
        Some(entry.visibility())
    }

    /// Add `entry` to the file, re-reading it first so concurrent writers keep each other's
    /// entries, and replacing it through a temp file so no reader sees it half-written.
    fn store(&self, key: &str, entry: CacheEntry) -> std::io::Result<()> {
        let mut map = read_cache(&self.cache_path);
        map.insert(key.to_string(), entry);
        *self.file.borrow_mut() = Some(map.clone());
        let dir = self
            .cache_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        std::fs::create_dir_all(&dir)?;
        let tmp = tempfile::NamedTempFile::new_in(&dir)?;
        serde_json::to_writer_pretty(tmp.as_file(), &map).map_err(std::io::Error::other)?;
        tmp.persist(&self.cache_path).map_err(|e| e.error)?;
        Ok(())
    }
}

impl VisibilitySource for GhVisibility {
    fn visibility(&self, owner: &str, name: &str) -> RepoVisibility {
        let key = cache_key(owner, name);
        if let Some(v) = self.seen.borrow().get(&key) {
            return *v;
        }
        if let Some(v) = self.cached(&key) {
            self.seen.borrow_mut().insert(key, v);
            return v;
        }
        GhVisibility::refresh(self, owner, name)
    }

    fn refresh(&self, owner: &str, name: &str) -> RepoVisibility {
        GhVisibility::refresh(self, owner, name)
    }
}

fn cache_key(owner: &str, name: &str) -> String {
    format!("{owner}/{name}").to_ascii_lowercase()
}

/// The cache file's entries; a missing or unreadable file is empty.
fn read_cache(path: &Path) -> CacheMap {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// `gh api repos/<owner>/<name> --jq .private`: `Some(true|false)`, `None` on any failure.
fn gh_fetch_private(owner: &str, name: &str) -> Option<bool> {
    let path = format!("repos/{owner}/{name}");
    let output = crate::github::build_gh_cmd(&["api", &path, "--jq", ".private"], None)
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    match String::from_utf8_lossy(&output.stdout).trim() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// What a matched word names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NameKind {
    /// A private repo's slug.
    Slug,
    /// A private repo's GitHub `owner/name`.
    Repo,
    /// A `github.com/owner/name` link to a private repo, its issues or PRs.
    Link,
    /// An owner whose registered repos are all private.
    Owner,
    /// A `PREFIX-<n>` ticket key of a private repo's declared prefix.
    TicketPrefix,
}

/// One private name, as searched for.
#[derive(Debug, Clone)]
struct PrivateName {
    /// Lowercase.
    word: String,
    kind: NameKind,
    /// The registered repo it names (its slug), or the owner for [`NameKind::Owner`].
    names: String,
}

/// A private name found in the text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NameMatch {
    /// The word as it appears in the text.
    pub text: String,
    pub kind: NameKind,
    /// The registered repo it names (its slug), or the owner for [`NameKind::Owner`].
    pub names: String,
}

impl NameMatch {
    /// What the match is, for the refusal message: "slug of the private registered repo `x`".
    pub fn describe(&self) -> String {
        let n = &self.names;
        match self.kind {
            NameKind::Slug => format!("slug of the private registered repo `{n}`"),
            NameKind::Repo => format!("GitHub name of the private registered repo `{n}`"),
            NameKind::Link => format!("link to the private registered repo `{n}`"),
            NameKind::Owner => format!("owner `{n}`, whose registered repos are all private"),
            NameKind::TicketPrefix => {
                format!("ticket key of the private registered repo `{n}`")
            }
        }
    }
}

/// The names of the private registered repos.
#[derive(Debug, Clone, Default)]
pub struct PrivateNames {
    names: Vec<PrivateName>,
    /// Lowercase ticket prefixes, each with the slug that declared it.
    prefixes: Vec<(String, String)>,
}

impl PrivateNames {
    /// Collect the names of every registered repo whose visibility is private or unknown.
    /// `exclude` is the target's `(owner, name)`: its own names, and its owner, are never
    /// searched for.
    pub fn collect(
        repos: &[Repo],
        config: &Config,
        source: &dyn VisibilitySource,
        exclude: Option<(&str, &str)>,
    ) -> Self {
        let excluded = |owner: &str, name: &str| {
            exclude
                .is_some_and(|(o, n)| o.eq_ignore_ascii_case(owner) && n.eq_ignore_ascii_case(name))
        };
        let excluded_owner =
            |owner: &str| exclude.is_some_and(|(o, _)| o.eq_ignore_ascii_case(owner));

        let mut out = PrivateNames::default();
        // owner (lowercase) → (display, all private so far)
        let mut owners: BTreeMap<String, (String, bool)> = BTreeMap::new();

        for repo in repos {
            let gh = crate::github::parse_github_remote(&repo.remote_url);
            let vis = match &gh {
                Some((o, n)) => source.visibility(o, n),
                None => RepoVisibility::Unknown,
            };
            if let Some((o, _)) = &gh {
                let e = owners
                    .entry(o.to_ascii_lowercase())
                    .or_insert_with(|| (o.clone(), true));
                e.1 &= vis.names_are_private();
            }
            if !vis.names_are_private() {
                continue;
            }
            if let Some((o, n)) = &gh {
                if excluded(o, n) {
                    continue;
                }
            }
            let slug = repo.slug.clone();
            out.push(&repo.slug, NameKind::Slug, &slug);
            if let Some((o, n)) = &gh {
                out.push(&format!("{o}/{n}"), NameKind::Repo, &slug);
                out.push(&format!("github.com/{o}/{n}"), NameKind::Link, &slug);
                // The bare repo name, when it differs from the slug, is a name too.
                if !n.eq_ignore_ascii_case(&repo.slug) {
                    out.push(n, NameKind::Slug, &slug);
                }
            }
            if let Some(settings) = config.repos.get(&repo.slug) {
                for p in &settings.ticket_prefixes {
                    let p = p.trim();
                    if !p.is_empty() {
                        out.prefixes.push((p.to_ascii_lowercase(), slug.clone()));
                    }
                }
            }
        }
        for (display, all_private) in owners.into_values() {
            if all_private && !excluded_owner(&display) {
                out.push(&display, NameKind::Owner, &display);
            }
        }
        out
    }

    fn push(&mut self, word: &str, kind: NameKind, names: &str) {
        let word = word.trim().to_ascii_lowercase();
        if word.is_empty() || self.names.iter().any(|n| n.word == word) {
            return;
        }
        self.names.push(PrivateName {
            word,
            kind,
            names: names.to_string(),
        });
    }

    /// Whether there is nothing to search for.
    pub fn is_empty(&self) -> bool {
        self.names.is_empty() && self.prefixes.is_empty()
    }

    /// The distinct private names in `text`, in order of first appearance. A longer name wins
    /// over a shorter one inside it (a link over the slug in it).
    pub fn find_matches(&self, text: &str) -> Vec<NameMatch> {
        let lower = text.to_ascii_lowercase();
        let bytes = lower.as_bytes();
        // (start, end, kind, names)
        let mut found: Vec<(usize, usize, NameKind, String)> = Vec::new();

        for name in &self.names {
            let strict_before = matches!(name.kind, NameKind::Repo);
            let mut from = 0;
            while let Some(pos) = lower[from..].find(&name.word) {
                let start = from + pos;
                let end = start + name.word.len();
                let before_ok = start == 0 || {
                    let b = bytes[start - 1];
                    !is_word_byte(b) && !(strict_before && (b == b'/' || b == b'.'))
                };
                let after_ok = end == bytes.len() || !is_word_byte(bytes[end]);
                if before_ok && after_ok {
                    found.push((start, end, name.kind.clone(), name.names.clone()));
                }
                from = start + 1;
            }
        }

        for (prefix, slug) in &self.prefixes {
            let mut from = 0;
            while let Some(pos) = lower[from..].find(prefix.as_str()) {
                let start = from + pos;
                from = start + 1;
                if start > 0 && is_word_byte(bytes[start - 1]) {
                    continue;
                }
                let dash = start + prefix.len();
                if bytes.get(dash) != Some(&b'-') {
                    continue;
                }
                let digits_end = bytes[dash + 1..]
                    .iter()
                    .position(|b| !b.is_ascii_digit())
                    .map_or(bytes.len(), |p| dash + 1 + p);
                if digits_end == dash + 1 {
                    continue;
                }
                if digits_end < bytes.len() && is_word_byte(bytes[digits_end]) {
                    continue;
                }
                found.push((start, digits_end, NameKind::TicketPrefix, slug.clone()));
            }
        }

        // Longest first; drop a match inside one already kept.
        found.sort_by(|a, b| (b.1 - b.0).cmp(&(a.1 - a.0)).then(a.0.cmp(&b.0)));
        let mut kept: Vec<(usize, usize, NameKind, String)> = Vec::new();
        for m in found {
            if kept.iter().any(|k| m.0 < k.1 && k.0 < m.1) {
                continue;
            }
            kept.push(m);
        }
        kept.sort_by_key(|m| m.0);

        let mut out: Vec<NameMatch> = Vec::new();
        for (start, end, kind, names) in kept {
            let word = &text[start..end];
            if out.iter().any(|m| m.text.eq_ignore_ascii_case(word)) {
                continue;
            }
            out.push(NameMatch {
                text: word.to_string(),
                kind,
                names,
            });
        }
        out
    }
}

/// A character that continues a word: letters, digits, `_` and `-`.
fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// Why a post was refused: the target and each private name found.
#[derive(Debug, Clone)]
pub struct PrivateNamesRefusal {
    /// The target, as `owner/name`.
    pub target: String,
    pub matches: Vec<NameMatch>,
    /// The target's visibility couldn't be read, so it was checked like a public repo.
    pub visibility_unknown: bool,
}

impl PrivateNamesRefusal {
    /// The full refusal, naming each match and what to write instead.
    pub fn message(&self) -> String {
        let mut s = format!(
            "refused to post to {}: the text names a private registered repo:\n",
            self.target
        );
        for m in &self.matches {
            s.push_str(&format!("  - `{}` ({})\n", m.text, m.describe()));
        }
        if self.visibility_unknown {
            s.push_str(&format!(
                "{}'s visibility could not be read, so it was checked like a public repo.\n",
                self.target
            ));
        }
        s.push_str(
            "Describe it generically instead, such as \"a downstream iOS repo, run `01…`\". \
             Run IDs are fine. Nothing was rewritten or posted.",
        );
        s
    }
}

/// What [`PrivateNamesGuard::check_target`] decided when it didn't refuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckOutcome {
    /// The target is private: nothing was checked.
    PrivateTarget,
    /// The text names no private registered repo.
    Allowed,
}

/// Resolve `target` (a registered slug, or `owner/name`) to its GitHub `(owner, name)`.
pub fn resolve_target(repos: &[Repo], target: &str) -> Result<(String, String)> {
    let target = target.trim();
    if let Some(repo) = repos.iter().find(|r| r.slug == target) {
        return crate::github::parse_github_remote(&repo.remote_url).ok_or_else(|| {
            ConductorError::InvalidInput(format!(
                "repo {target} has no GitHub remote: {}",
                repo.remote_url
            ))
        });
    }
    match target.split_once('/') {
        Some((o, n)) if !o.is_empty() && !n.is_empty() && !n.contains('/') => {
            Ok((o.to_string(), n.trim_end_matches(".git").to_string()))
        }
        _ => Err(ConductorError::InvalidInput(format!(
            "unknown target {target:?}: pass a registered repo slug or owner/name"
        ))),
    }
}

/// The check itself, with the repos already listed and the target resolved.
fn check_texts(
    repos: &[Repo],
    config: &Config,
    source: &dyn VisibilitySource,
    owner: &str,
    name: &str,
    texts: &[&str],
) -> Result<CheckOutcome> {
    let target_vis = source.visibility(owner, name);
    if target_vis == RepoVisibility::Private {
        return Ok(CheckOutcome::PrivateTarget);
    }
    let names = PrivateNames::collect(repos, config, source, Some((owner, name)));
    let mut matches: Vec<NameMatch> = Vec::new();
    for text in texts {
        for m in names.find_matches(text) {
            if !matches.iter().any(|x| x.text.eq_ignore_ascii_case(&m.text)) {
                matches.push(m);
            }
        }
    }
    if matches.is_empty() {
        return Ok(CheckOutcome::Allowed);
    }
    Err(ConductorError::PrivateNamesInText(Box::new(
        PrivateNamesRefusal {
            target: format!("{owner}/{name}"),
            matches,
            visibility_unknown: target_vis == RepoVisibility::Unknown,
        },
    )))
}

/// The check run before a GitHub write: refuses text naming a private registered repo.
/// [`crate::github::create_github_issue`] takes one, so no caller can post an issue without it.
pub struct PrivateNamesGuard<'a> {
    conn: &'a Connection,
    config: &'a Config,
    source: &'a dyn VisibilitySource,
}

impl<'a> PrivateNamesGuard<'a> {
    pub fn new(conn: &'a Connection, config: &'a Config, source: &'a dyn VisibilitySource) -> Self {
        Self {
            conn,
            config,
            source,
        }
    }

    /// `Ok(())` when `texts` may be posted to `owner/name`.
    pub fn check(&self, owner: &str, name: &str, texts: &[&str]) -> Result<()> {
        self.run(|_| Ok((owner.to_string(), name.to_string())), texts)
            .map(|_| ())
    }

    /// Check `texts` before posting them to `target` (a registered slug or `owner/name`).
    ///
    /// A private target is never checked. A public or unknown one is refused with
    /// [`ConductorError::PrivateNamesInText`] when the text names a private registered repo.
    pub fn check_target(&self, target: &str, texts: &[&str]) -> Result<CheckOutcome> {
        self.run(|repos| resolve_target(repos, target), texts)
    }

    /// The one place that lists the registered repos and runs the check.
    fn run(
        &self,
        resolve: impl FnOnce(&[Repo]) -> Result<(String, String)>,
        texts: &[&str],
    ) -> Result<CheckOutcome> {
        let repos = RepoManager::new(self.conn, self.config).list()?;
        let (owner, name) = resolve(&repos)?;
        check_texts(&repos, self.config, self.source, &owner, &name, texts)
    }
}

/// What [`refresh_on_register`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegisterRefresh {
    /// The remote isn't on GitHub, so there is nothing to read.
    NoGithubRemote,
    /// The visibility was read and cached.
    Refreshed(RepoVisibility),
}

impl RegisterRefresh {
    /// The note to show a person after registering, when the visibility could not be read.
    pub fn note(&self, slug: &str) -> Option<String> {
        match self {
            RegisterRefresh::Refreshed(RepoVisibility::Unknown) => Some(format!(
                "gh could not read {slug}'s visibility, so its names count as private until it \
                 can (docs/private-names.md)"
            )),
            _ => None,
        }
    }
}

/// Read the newly registered repo `slug`'s visibility through `source` and cache it (`repo
/// register`, CLI and MCP alike). Production passes [`GhVisibility::default_cache`]; tests pass
/// [`FixedVisibility`]. Best effort for the caller: an unread visibility is fetched at the next
/// check.
pub fn refresh_on_register(
    conn: &Connection,
    config: &Config,
    slug: &str,
    source: &dyn VisibilitySource,
) -> Result<RegisterRefresh> {
    let repo = RepoManager::new(conn, config).get_by_slug(slug)?;
    let Some((owner, name)) = crate::github::parse_github_remote(&repo.remote_url) else {
        return Ok(RegisterRefresh::NoGithubRemote);
    };
    Ok(RegisterRefresh::Refreshed(source.refresh(&owner, &name)))
}

/// The line to show a person after `repo register` (CLI and MCP alike), or `None` when the
/// visibility was read. A failed refresh is reported too, with the `note: ` prefix included, so
/// the two callers print the same text.
pub fn register_visibility_note(
    conn: &Connection,
    config: &Config,
    slug: &str,
    source: &dyn VisibilitySource,
) -> Option<String> {
    let note = match refresh_on_register(conn, config, slug, source) {
        Ok(r) => r.note(slug)?,
        Err(e) => format!("could not read {slug}'s visibility: {e}"),
    };
    Some(format!("note: {note}"))
}

/// An in-memory [`VisibilitySource`]: `owner/name` (any case) → visibility; anything else is
/// [`RepoVisibility::Unknown`].
#[derive(Debug, Clone, Default)]
pub struct FixedVisibility(pub HashMap<String, RepoVisibility>);

impl FixedVisibility {
    pub fn with(mut self, owner_name: &str, vis: RepoVisibility) -> Self {
        self.0.insert(owner_name.to_ascii_lowercase(), vis);
        self
    }
}

impl VisibilitySource for FixedVisibility {
    fn visibility(&self, owner: &str, name: &str) -> RepoVisibility {
        self.0
            .get(&cache_key(owner, name))
            .copied()
            .unwrap_or(RepoVisibility::Unknown)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RepoUserSettings;
    use crate::test_helpers::t0;
    use std::cell::Cell;
    use std::rc::Rc;

    fn repo(slug: &str, remote: &str) -> Repo {
        Repo {
            id: crate::new_id(),
            slug: slug.into(),
            local_path: format!("/tmp/{slug}"),
            remote_url: remote.into(),
            default_branch: "main".into(),
            workspace_dir: format!("/tmp/ws/{slug}"),
            created_at: String::new(),
            model: None,
            allow_agent_issue_creation: false,
            runtime_overrides: None,
        }
    }

    fn setup() -> (Vec<Repo>, FixedVisibility) {
        let repos = vec![
            repo("secret-ios", "git@github.com:acme/secret-ios.git"),
            repo("open-tool", "https://github.com/devco/open-tool"),
            repo(
                "devco-internal",
                "https://github.com/devco/devco-internal.git",
            ),
        ];
        let src = FixedVisibility::default()
            .with("acme/secret-ios", RepoVisibility::Private)
            .with("devco/open-tool", RepoVisibility::Public)
            .with("devco/devco-internal", RepoVisibility::Private);
        (repos, src)
    }

    fn words(ms: &[NameMatch]) -> Vec<&str> {
        ms.iter().map(|m| m.text.as_str()).collect()
    }

    #[test]
    fn slug_repo_and_link_match() {
        let (repos, src) = setup();
        let names = PrivateNames::collect(&repos, &Config::default(), &src, None);
        let ms = names.find_matches(
            "Seen in Secret-iOS, see acme/secret-ios and https://github.com/acme/secret-ios/issues/12.",
        );
        assert_eq!(
            words(&ms),
            vec![
                "Secret-iOS",
                "acme/secret-ios",
                "github.com/acme/secret-ios"
            ]
        );
        assert_eq!(ms[0].kind, NameKind::Slug);
        assert_eq!(ms[1].kind, NameKind::Repo);
        assert_eq!(ms[2].kind, NameKind::Link);
        assert_eq!(ms[2].names, "secret-ios");
    }

    #[test]
    fn slug_inside_a_longer_word_does_not_match() {
        let (repos, src) = setup();
        let names = PrivateNames::collect(&repos, &Config::default(), &src, None);
        assert!(names.find_matches("my-secret-ios-fork").is_empty());
        assert!(names.find_matches("secret-ios_v2").is_empty());
        assert!(names.find_matches("public text only").is_empty());
    }

    #[test]
    fn all_private_owner_matches_and_mixed_owner_does_not() {
        let (repos, src) = setup();
        let names = PrivateNames::collect(&repos, &Config::default(), &src, None);
        let ms = names.find_matches("acme makes things; devco too");
        assert_eq!(words(&ms), vec!["acme"]);
        assert_eq!(ms[0].kind, NameKind::Owner);
    }

    #[test]
    fn public_repo_names_do_not_match() {
        let (repos, src) = setup();
        let names = PrivateNames::collect(&repos, &Config::default(), &src, None);
        assert!(names
            .find_matches("open-tool and devco/open-tool")
            .is_empty());
    }

    fn with_prefix(slug: &str, prefix: &str) -> Config {
        let mut config = Config::default();
        config.repos.insert(
            slug.into(),
            RepoUserSettings {
                ticket_prefixes: vec![prefix.into()],
                ..Default::default()
            },
        );
        config
    }

    #[test]
    fn ticket_prefix_matches_only_prefix_dash_number() {
        let (repos, src) = setup();
        let config = with_prefix("secret-ios", "ABC");
        let names = PrivateNames::collect(&repos, &config, &src, None);
        let ms = names.find_matches("Fixes ABC-123 and abc-7.");
        assert_eq!(words(&ms), vec!["ABC-123", "abc-7"]);
        assert!(ms.iter().all(|m| m.kind == NameKind::TicketPrefix));
        for text in [
            "XABC-123",
            "ABCD-1",
            "ABC alone",
            "ABC-12x",
            "ABC-",
            "x_ABC-1",
        ] {
            assert!(names.find_matches(text).is_empty(), "{text} matched");
        }
    }

    #[test]
    fn a_public_repos_ticket_prefix_is_not_a_name() {
        let (repos, src) = setup();
        let config = with_prefix("open-tool", "OPN");
        let names = PrivateNames::collect(&repos, &config, &src, None);
        assert!(names.find_matches("OPN-4").is_empty());
    }

    #[test]
    fn unknown_visibility_counts_as_private() {
        let repos = vec![repo("mystery", "https://github.com/someone/mystery")];
        let names = PrivateNames::collect(
            &repos,
            &Config::default(),
            &FixedVisibility::default(),
            None,
        );
        assert_eq!(words(&names.find_matches("mystery")), vec!["mystery"]);
    }

    #[test]
    fn run_ids_are_never_names() {
        let (repos, src) = setup();
        let names = PrivateNames::collect(&repos, &Config::default(), &src, None);
        assert!(names
            .find_matches("run 01MAD2KSHQ3RBCMGTQSHVAT1FE failed")
            .is_empty());
    }

    #[test]
    fn a_private_target_is_never_checked() {
        let (repos, src) = setup();
        let out = check_texts(
            &repos,
            &Config::default(),
            &src,
            "devco",
            "devco-internal",
            &["secret-ios ABC-1"],
        )
        .unwrap();
        assert_eq!(out, CheckOutcome::PrivateTarget);
    }

    #[test]
    fn a_private_target_with_unknown_names_is_accepted() {
        let (mut repos, src) = setup();
        repos.push(repo("mystery", "https://github.com/someone/mystery"));
        let out = check_texts(
            &repos,
            &Config::default(),
            &src,
            "acme",
            "secret-ios",
            &["mystery"],
        )
        .unwrap();
        assert_eq!(out, CheckOutcome::PrivateTarget);
    }

    #[test]
    fn a_public_target_is_refused_naming_each_match() {
        let (repos, src) = setup();
        let err = check_texts(
            &repos,
            &Config::default(),
            &src,
            "devco",
            "open-tool",
            &["title", "seen in secret-ios"],
        )
        .unwrap_err();
        let ConductorError::PrivateNamesInText(r) = &err else {
            panic!("{err:?}")
        };
        assert_eq!(r.target, "devco/open-tool");
        assert!(!r.visibility_unknown);
        let msg = err.to_string();
        assert!(msg.contains("`secret-ios`"), "{msg}");
        assert!(msg.contains("generic"), "{msg}");
        assert!(msg.contains("Run IDs are fine"), "{msg}");
    }

    #[test]
    fn a_public_target_with_clean_text_is_allowed() {
        let (repos, src) = setup();
        let out = check_texts(
            &repos,
            &Config::default(),
            &src,
            "devco",
            "open-tool",
            &["a downstream iOS repo, run 01MAD2KSHQ3RBCMGTQSHVAT1FE"],
        )
        .unwrap();
        assert_eq!(out, CheckOutcome::Allowed);
    }

    #[test]
    fn an_unknown_or_unregistered_target_is_checked_and_says_so() {
        let (repos, src) = setup();
        let err = check_texts(
            &repos,
            &Config::default(),
            &src,
            "stranger",
            "elsewhere",
            &["secret-ios"],
        )
        .unwrap_err();
        let ConductorError::PrivateNamesInText(r) = &err else {
            panic!("{err:?}")
        };
        assert!(r.visibility_unknown);
        assert!(err.to_string().contains("could not be read"), "{err}");
    }

    #[test]
    fn the_targets_own_names_are_not_searched() {
        // devco-internal is private; posting to it is skipped anyway, so make the target an
        // unknown registered repo whose names would otherwise count.
        let (mut repos, src) = setup();
        repos.push(repo("mystery", "https://github.com/someone/mystery"));
        let out = check_texts(
            &repos,
            &Config::default(),
            &src,
            "someone",
            "mystery",
            &["about mystery and someone/mystery"],
        )
        .unwrap();
        assert_eq!(out, CheckOutcome::Allowed);
    }

    #[test]
    fn resolve_target_takes_a_slug_or_owner_name() {
        let (repos, _) = setup();
        assert_eq!(
            resolve_target(&repos, "secret-ios").unwrap(),
            ("acme".into(), "secret-ios".into())
        );
        assert_eq!(
            resolve_target(&repos, "x/y").unwrap(),
            ("x".into(), "y".into())
        );
        assert!(resolve_target(&repos, "nope").is_err());
        let gitlab = vec![repo("gl", "https://gitlab.com/x/y")];
        assert!(resolve_target(&gitlab, "gl").is_err());
    }

    fn counting(result: Option<bool>) -> (Fetch, Rc<Cell<u32>>) {
        let calls = Rc::new(Cell::new(0));
        let c = calls.clone();
        (
            Box::new(move |_: &str, _: &str| {
                c.set(c.get() + 1);
                result
            }),
            calls,
        )
    }

    #[test]
    fn cache_fresh_entry_is_not_refetched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vis.json");
        let (fetch, calls) = counting(Some(true));
        let src = GhVisibility::with_fetch(path.clone(), fetch).with_clock(t0);
        assert_eq!(src.visibility("A", "b"), RepoVisibility::Private);
        assert_eq!(calls.get(), 1);

        // A new instance reads the file instead of fetching.
        let (fetch, calls) = counting(Some(false));
        let src = GhVisibility::with_fetch(path.clone(), fetch).with_clock(t0);
        assert_eq!(src.visibility("a", "B"), RepoVisibility::Private);
        assert_eq!(calls.get(), 0);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"a/b\""), "{raw}");
    }

    #[test]
    fn cache_stale_entry_is_refetched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vis.json");
        let old = (t0() - Duration::hours(VISIBILITY_TTL_HOURS + 1)).to_rfc3339();
        std::fs::write(
            &path,
            format!(r#"{{"a/b": {{"private": true, "checked_at": "{old}"}}}}"#),
        )
        .unwrap();
        let (fetch, calls) = counting(Some(false));
        let src = GhVisibility::with_fetch(path.clone(), fetch).with_clock(t0);
        assert_eq!(src.visibility("a", "b"), RepoVisibility::Public);
        assert_eq!(calls.get(), 1);
        assert!(!read_cache(&path)["a/b"].private);
    }

    #[test]
    fn cache_failure_is_cached_briefly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vis.json");
        let (fetch, calls) = counting(None);
        let src = GhVisibility::with_fetch(path.clone(), fetch).with_clock(t0);
        assert_eq!(src.visibility("a", "b"), RepoVisibility::Unknown);
        assert_eq!(calls.get(), 1);
        assert!(read_cache(&path)["a/b"].unknown);

        // A new instance inside the failure TTL doesn't ask again.
        let (fetch, calls) = counting(Some(true));
        let src = GhVisibility::with_fetch(path.clone(), fetch).with_clock(t0);
        assert_eq!(src.visibility("a", "b"), RepoVisibility::Unknown);
        assert_eq!(calls.get(), 0);

        // Past it, the lookup is retried.
        let old = (t0() - Duration::minutes(VISIBILITY_FAILURE_TTL_MINUTES + 1)).to_rfc3339();
        std::fs::write(
            &path,
            format!(r#"{{"a/b": {{"private": false, "unknown": true, "checked_at": "{old}"}}}}"#),
        )
        .unwrap();
        let (fetch, calls) = counting(Some(true));
        let src = GhVisibility::with_fetch(path, fetch).with_clock(t0);
        assert_eq!(src.visibility("a", "b"), RepoVisibility::Private);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn refresh_on_register_reads_through_the_source() {
        let conn = crate::test_helpers::create_test_conn();
        let config = Config::default();
        RepoManager::new(&conn, &config)
            .register("sec", "/tmp/s", "https://github.com/acme/sec.git", None)
            .unwrap();
        let src = FixedVisibility::default().with("acme/sec", RepoVisibility::Private);
        let got = refresh_on_register(&conn, &config, "sec", &src).unwrap();
        assert_eq!(got, RegisterRefresh::Refreshed(RepoVisibility::Private));
        assert_eq!(got.note("sec"), None);
        let unknown = refresh_on_register(&conn, &config, "sec", &FixedVisibility::default());
        let note = unknown.unwrap().note("sec").unwrap();
        assert!(note.contains("sec"), "{note}");
    }

    #[test]
    fn register_visibility_note_reports_unknown_and_errors() {
        let conn = crate::test_helpers::create_test_conn();
        let config = Config::default();
        RepoManager::new(&conn, &config)
            .register("sec", "/tmp/s", "https://github.com/acme/sec.git", None)
            .unwrap();
        let known = FixedVisibility::default().with("acme/sec", RepoVisibility::Private);
        assert_eq!(
            register_visibility_note(&conn, &config, "sec", &known),
            None
        );
        let note =
            register_visibility_note(&conn, &config, "sec", &FixedVisibility::default()).unwrap();
        assert!(note.starts_with("note: ") && note.contains("sec"), "{note}");
        let err =
            register_visibility_note(&conn, &config, "nope", &FixedVisibility::default()).unwrap();
        assert!(
            err.starts_with("note: could not read nope's visibility"),
            "{err}"
        );
    }

    #[test]
    fn refresh_on_register_non_github_remote() {
        let conn = crate::test_helpers::create_test_conn();
        let config = Config::default();
        RepoManager::new(&conn, &config)
            .register("local", "/tmp/l", "https://example.com/x/y.git", None)
            .unwrap();
        assert_eq!(
            refresh_on_register(&conn, &config, "local", &FixedVisibility::default()).unwrap(),
            RegisterRefresh::NoGithubRemote
        );
    }

    #[test]
    fn guard_check_target_reads_registered_repos() {
        let conn = crate::test_helpers::create_test_conn();
        let config = Config::default();
        let mgr = RepoManager::new(&conn, &config);
        mgr.register(
            "secret-ios",
            "/tmp/s",
            "git@github.com:acme/secret-ios.git",
            None,
        )
        .unwrap();
        mgr.register(
            "open-tool",
            "/tmp/o",
            "https://github.com/devco/open-tool",
            None,
        )
        .unwrap();
        let (_, src) = setup();
        let guard = PrivateNamesGuard::new(&conn, &config, &src);
        let err = guard
            .check_target("open-tool", &["secret-ios"])
            .unwrap_err();
        assert!(matches!(err, ConductorError::PrivateNamesInText(_)));
        assert_eq!(
            guard.check_target("secret-ios", &["secret-ios"]).unwrap(),
            CheckOutcome::PrivateTarget
        );
        assert_eq!(
            guard.check_target("acme/secret-ios", &["x"]).unwrap(),
            CheckOutcome::PrivateTarget
        );
    }
}
