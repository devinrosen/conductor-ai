//! Per-repo `[[notify.hooks]]`, declared in a registered repo's committed
//! `.conductor/config.toml`.
//!
//! The table is read from the **commit** the repo's local default branch points at
//! (`git show <sha>:.conductor/config.toml` in the main checkout), never from a worktree or
//! from the checkout's working tree, so a ticket branch, an agent commit or an uncommitted
//! edit can't add or change a hook. A hook names a committed `script`; its blob is copied to
//! `~/.conductor/cache/repo-hooks/<slug>/<blob-sha>` and that copy runs from the main
//! checkout. `run`, `url` and `headers` are rejected, one entry at a time.
//!
//! Whether a repo's hooks run at all is the user's call: `[repos.<slug>] trust_hooks = true`.
//! Reading and parsing happens here whatever the trust, so `conductor notify hooks` can list
//! hooks that are declared but not trusted. The dispatch path asks [`trusted_repo_hooks`],
//! which is only called for trusted repos.

use std::collections::HashMap;
use std::path::{Component, Path};
use std::process::Command;
use std::sync::{Arc, LazyLock, Mutex};

use rusqlite::Connection;

use crate::config::{conductor_dir, HookConfig};

use super::catalog::{on_matches_kind, unmatched_on_arms};

const CONFIG_PATH: &str = ".conductor/config.toml";

/// How long a cached result is trusted without asking git whether the branch moved, when no
/// cached hook listens to the event. Also how long a failed load waits before retrying.
const RECHECK_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

/// Where a `[[notify.hooks]]` entry lives, for messages. `idx` is 1-based.
fn hook_location(slug: &str, idx: usize) -> String {
    format!("[[notify.hooks]] #{idx} in {slug}/{CONFIG_PATH}")
}

/// Record a rejected entry whose failure came from git or the filesystem, so the result
/// isn't treated as final.
fn reject_transient(loaded: &mut LoadedRepoHooks, slug: &str, idx: usize, e: String) {
    loaded
        .rejected
        .push(format!("{}: {e}", hook_location(slug, idx)));
    loaded.transient_failure = true;
}

/// One accepted `[[notify.hooks]]` entry of a repo.
#[derive(Debug, Clone)]
pub struct RepoHook {
    /// The repo-relative script path, as committed (normalised).
    pub script: String,
    /// The hook as dispatch runs it: `repo` forced to the repo's slug, and `run` set to
    /// the cached copy of the script. `run` is `None` when loaded only for listing.
    pub config: HookConfig,
}

/// A repo's hooks as committed on its default branch.
#[derive(Debug, Clone, Default)]
pub struct LoadedRepoHooks {
    /// The local default branch the hooks were read from.
    pub branch: String,
    /// The commit that branch pointed at.
    pub commit: String,
    pub hooks: Vec<RepoHook>,
    /// One message per rejected entry (or an unreadable table), for logs and the listing.
    pub rejected: Vec<String>,
    /// A git or filesystem step failed (as opposed to the repo declaring something wrong).
    /// Such a result is cached only briefly, so a later call tries again.
    pub transient_failure: bool,
}

impl LoadedRepoHooks {
    /// First 7 characters of the commit.
    pub fn short_commit(&self) -> &str {
        self.commit.get(..7).unwrap_or(&self.commit)
    }
}

/// Quote `s` for a POSIX shell as one word.
pub(crate) fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn git(local_path: &str, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(local_path)
        .args(args)
        .output()
        .map_err(|e| format!("git {}: {e}", args.first().copied().unwrap_or("")))?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(format!(
            "git {} failed: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// The commit the local branch `refs/heads/<branch>` points at. Naming the full ref means a
/// tag or a remote-tracking ref of the same name can't stand in for the branch.
pub(crate) fn resolve_branch_commit(local_path: &str, branch: &str) -> Result<String, String> {
    let spec = format!("refs/heads/{branch}^{{commit}}");
    let out = git(local_path, &["rev-parse", "--verify", "--quiet", &spec])?;
    let sha = String::from_utf8_lossy(&out).trim().to_string();
    if sha.is_empty() {
        Err(format!("branch {branch} not found"))
    } else {
        Ok(sha)
    }
}

/// Normalise a repo-relative script path: strips `./`, rejects absolute paths and `..`.
fn normalize_script_path(script: &str) -> Result<String, String> {
    let mut parts: Vec<String> = Vec::new();
    for c in Path::new(script).components() {
        match c {
            Component::Normal(p) => parts.push(p.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir => return Err("`script` may not contain `..`".into()),
            Component::RootDir | Component::Prefix(_) => {
                return Err("`script` must be a repo-relative path".into())
            }
        }
    }
    if parts.is_empty() {
        return Err("`script` is empty".into());
    }
    Ok(parts.join("/"))
}

/// The blob SHA of `path` in commit `commit`: `Ok(None)` when the path isn't a regular
/// (non-symlink) file there, `Err` when git itself failed.
fn tree_blob(local_path: &str, commit: &str, path: &str) -> Result<Option<String>, String> {
    let out = git(local_path, &["ls-tree", commit, "--", path])?;
    let text = String::from_utf8_lossy(&out);
    let Some((meta, name)) = text.lines().next().and_then(|l| l.split_once('\t')) else {
        return Ok(None);
    };
    if name != path {
        return Ok(None);
    }
    let mut it = meta.split_whitespace();
    let (Some(mode), Some(kind), Some(sha)) = (it.next(), it.next(), it.next()) else {
        return Ok(None);
    };
    Ok((kind == "blob" && mode.starts_with("100")).then(|| sha.to_string()))
}

/// Copy blob `blob_sha` to `<cache>/repo-hooks/<slug>/<blob_sha>` (mode 0755) unless it's
/// there already, and return that path. Content-addressed, written to a temp file and renamed
/// into place, so concurrent writers produce the same bytes and a reader never sees a
/// partial file.
fn materialize_script(local_path: &str, slug: &str, blob_sha: &str) -> Result<String, String> {
    let dir = conductor_dir()
        .join("cache")
        .join("repo-hooks")
        .join(slug.replace(['/', '\\'], "_"));
    let dest = dir.join(blob_sha);
    if !dest.exists() {
        std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        let bytes = git(local_path, &["cat-file", "blob", blob_sha])?;
        let tmp = dir.join(format!(
            ".{blob_sha}.{}.{}.tmp",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::write(&tmp, &bytes).map_err(|e| format!("write {}: {e}", tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("chmod {}: {e}", tmp.display()))?;
        }
        std::fs::rename(&tmp, &dest).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("install {}: {e}", dest.display())
        })?;
    }
    Ok(dest.to_string_lossy().into_owned())
}

/// Parse one `[[notify.hooks]]` entry of a repo's config. `idx` is 1-based, for messages.
/// Returns the hook (with `run` unset) and its normalised script path.
fn parse_entry(
    slug: &str,
    idx: usize,
    entry: &toml::Value,
) -> Result<(HookConfig, String), String> {
    let at = hook_location(slug, idx);
    let Some(table) = entry.as_table() else {
        return Err(format!("{at}: not a table"));
    };
    if table.contains_key("run") {
        return Err(format!(
            "{at}: `run` isn't allowed in repo config; commit a script and name it with \
             `script = \"path\"`"
        ));
    }
    if table.contains_key("url") || table.contains_key("headers") {
        return Err(format!(
            "{at}: `url` hooks aren't allowed in repo config (shell scripts only)"
        ));
    }
    let Some(script) = table.get("script").and_then(|v| v.as_str()) else {
        return Err(format!(
            "{at}: missing `script` (a repo-relative path to a committed script)"
        ));
    };
    let script = normalize_script_path(script).map_err(|e| format!("{at}: {e}"))?;
    let mut rest = table.clone();
    rest.remove("script");
    let mut hook: HookConfig = toml::Value::Table(rest)
        .try_into()
        .map_err(|e| format!("{at}: {e}"))?;
    // The repo can't choose whose events it sees: its own only.
    hook.repo = Some(slug.to_string());
    for arm in unmatched_on_arms(&hook.on) {
        tracing::warn!(
            repo = slug,
            "{at} on = \"{}\": `{arm}` matches no event",
            hook.on
        );
    }
    Ok((hook, script))
}

/// Read and parse the hooks committed in `commit`. With `materialize`, also copy each
/// script out of the tree and set the hook's `run`; without, only check the script exists.
fn load_from_commit(
    slug: &str,
    local_path: &str,
    branch: &str,
    commit: &str,
    materialize: bool,
) -> LoadedRepoHooks {
    let mut loaded = LoadedRepoHooks {
        branch: branch.to_string(),
        commit: commit.to_string(),
        ..Default::default()
    };
    // A commit without the file means no hooks; a git failure is reported, not hidden.
    let bytes = match tree_blob(local_path, commit, CONFIG_PATH).and_then(|blob| {
        blob.map(|b| git(local_path, &["cat-file", "blob", &b]))
            .transpose()
    }) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return loaded,
        Err(e) => {
            loaded.rejected.push(format!("{slug}/{CONFIG_PATH}: {e}"));
            loaded.transient_failure = true;
            return loaded;
        }
    };
    let doc: toml::Table = match String::from_utf8_lossy(&bytes).parse() {
        Ok(t) => t,
        Err(e) => {
            loaded
                .rejected
                .push(format!("{slug}/{CONFIG_PATH} isn't valid TOML: {e}"));
            return loaded;
        }
    };
    let Some(entries) = doc
        .get("notify")
        .and_then(|n| n.get("hooks"))
        .and_then(|h| h.as_array())
    else {
        return loaded;
    };

    for (i, entry) in entries.iter().enumerate() {
        let idx = i + 1;
        let (mut hook, script) = match parse_entry(slug, idx, entry) {
            Ok(v) => v,
            Err(msg) => {
                loaded.rejected.push(msg);
                continue;
            }
        };
        let blob = match tree_blob(local_path, commit, &script) {
            Ok(Some(blob)) => blob,
            Ok(None) => {
                loaded.rejected.push(format!(
                    "{}: script {script} isn't in {branch}@{}",
                    hook_location(slug, idx),
                    loaded.short_commit()
                ));
                continue;
            }
            Err(e) => {
                reject_transient(&mut loaded, slug, idx, e);
                continue;
            }
        };
        if materialize {
            match materialize_script(local_path, slug, &blob) {
                Ok(cached) => {
                    hook.run = Some(format!(
                        "cd {} && exec {}",
                        shell_quote(local_path),
                        shell_quote(&cached)
                    ));
                }
                Err(e) => {
                    reject_transient(&mut loaded, slug, idx, e);
                    continue;
                }
            }
        }
        loaded.hooks.push(RepoHook {
            script,
            config: hook,
        });
    }
    loaded
}

/// What a repo's default branch resolved to, keyed so the config read is skipped while the
/// checkout's `.conductor/config.toml` is unchanged.
struct BranchEntry {
    local_path: String,
    global_default: String,
    stamp: Option<(std::time::SystemTime, u64)>,
    branch: String,
}

static BRANCHES: LazyLock<Mutex<HashMap<String, BranchEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// `(modified, length)` of the checkout's `.conductor/config.toml`, `None` when absent.
fn config_stamp(local_path: &str) -> Option<(std::time::SystemTime, u64)> {
    let m = std::fs::metadata(Path::new(local_path).join(CONFIG_PATH)).ok()?;
    Some((m.modified().ok()?, m.len()))
}

/// The repo's default branch and the commit that local branch points at. The branch comes
/// from a per-repo cache invalidated when the config file's stamp changes; the commit is
/// always a fresh `git rev-parse`.
fn resolve_head(
    slug: &str,
    local_path: &str,
    global_default_branch: &str,
) -> Result<(String, String), String> {
    let stamp = config_stamp(local_path);
    let cached = BRANCHES.lock().ok().and_then(|c| {
        c.get(slug)
            .filter(|e| {
                stamp.is_some()
                    && e.stamp == stamp
                    && e.local_path == local_path
                    && e.global_default == global_default_branch
            })
            .map(|e| e.branch.clone())
    });
    let branch = match cached {
        Some(b) => b,
        None => {
            let b = crate::repo::resolve_default_branch(slug, local_path, global_default_branch);
            if let Ok(mut c) = BRANCHES.lock() {
                c.insert(
                    slug.to_string(),
                    BranchEntry {
                        local_path: local_path.to_string(),
                        global_default: global_default_branch.to_string(),
                        stamp,
                        branch: b.clone(),
                    },
                );
            }
            b
        }
    };
    let commit = resolve_branch_commit(local_path, &branch)?;
    Ok((branch, commit))
}

/// The hooks a repo declares on its default branch, whether or not the user trusts them.
/// Not cached and copies no scripts, for the listing. `Err` when the branch can't be
/// resolved.
pub fn declared_repo_hooks(
    slug: &str,
    local_path: &str,
    global_default_branch: &str,
) -> Result<LoadedRepoHooks, String> {
    let (branch, commit) = resolve_head(slug, local_path, global_default_branch)?;
    Ok(load_from_commit(slug, local_path, &branch, &commit, false))
}

struct CacheEntry {
    local_path: String,
    commit: String,
    loaded: Arc<LoadedRepoHooks>,
    /// When git last confirmed `commit` was the branch tip (or the load happened).
    verified: std::time::Instant,
    /// Set for a result that came from a git failure: reuse it until then, then reload.
    retry_after: Option<std::time::Instant>,
}

static CACHE: LazyLock<Mutex<HashMap<String, CacheEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The runnable hooks of a repo the user trusts, read from its default branch's commit.
///
/// One `git rev-parse` per call, except that an event no cached hook listens to is answered
/// from the cache while the entry was verified within [`RECHECK_AFTER`]. The parsed hooks are
/// cached per repo until the commit (or the checkout's path) changes; a result that came
/// from a git failure, including a branch that can't be resolved, is cached too, but only
/// until [`RECHECK_AFTER`] passes.
/// Returns `None` when the repo isn't registered, its branch can't be resolved, or it
/// declares nothing. The caller checks trust.
pub(crate) fn trusted_repo_hooks(
    conn: &Connection,
    slug: &str,
    global_default_branch: &str,
    event_kind: &str,
) -> Option<Arc<LoadedRepoHooks>> {
    if let Ok(cache) = CACHE.lock() {
        if let Some(e) = cache.get(slug) {
            let fresh = e.verified.elapsed() < RECHECK_AFTER;
            if fresh
                && !e
                    .loaded
                    .hooks
                    .iter()
                    .any(|h| on_matches_kind(&h.config.on, event_kind))
            {
                return None;
            }
        }
    }
    let local_path: String = match conn.query_row(
        "SELECT local_path FROM repos WHERE slug = ?1",
        [slug],
        |row| row.get(0),
    ) {
        Ok(p) => p,
        Err(rusqlite::Error::QueryReturnedNoRows) => return None,
        Err(e) => {
            tracing::warn!(
                repo = slug,
                "repo hooks skipped: looking up the repo failed: {e}"
            );
            return None;
        }
    };
    let (branch, commit) = match resolve_head(slug, &local_path, global_default_branch) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(repo = slug, "repo hooks skipped: {e}");
            // Back off like a failed load: an empty entry makes the fast path answer
            // every event without SQL, git or this warning until RECHECK_AFTER passes.
            // The empty commit is a sentinel no resolved commit equals, so the entry
            // is never reused once the branch resolves again.
            let now = std::time::Instant::now();
            if let Ok(mut cache) = CACHE.lock() {
                cache.insert(
                    slug.to_string(),
                    CacheEntry {
                        local_path,
                        commit: String::new(),
                        loaded: Arc::new(LoadedRepoHooks {
                            transient_failure: true,
                            ..Default::default()
                        }),
                        verified: now,
                        retry_after: Some(now + RECHECK_AFTER),
                    },
                );
            }
            return None;
        }
    };
    if let Ok(mut cache) = CACHE.lock() {
        if let Some(e) = cache.get_mut(slug) {
            let waiting = e.retry_after.is_some_and(|t| std::time::Instant::now() < t);
            let reusable = e.retry_after.is_none() || waiting;
            if e.commit == commit && e.local_path == local_path && reusable {
                e.verified = std::time::Instant::now();
                return Some(e.loaded.clone()).filter(|l| !l.hooks.is_empty());
            }
        }
    }
    // Load without holding the lock: this runs git.
    let loaded = Arc::new(load_from_commit(slug, &local_path, &branch, &commit, true));
    for msg in &loaded.rejected {
        tracing::warn!(repo = slug, "repo hook rejected: {msg}");
    }
    let now = std::time::Instant::now();
    if let Ok(mut cache) = CACHE.lock() {
        cache.insert(
            slug.to_string(),
            CacheEntry {
                local_path,
                commit,
                loaded: loaded.clone(),
                verified: now,
                retry_after: loaded.transient_failure.then(|| now + RECHECK_AFTER),
            },
        );
    }
    (!loaded.hooks.is_empty()).then_some(loaded)
}

/// Test hook: age a repo's cache entry so [`RECHECK_AFTER`] has passed since git last
/// confirmed it (`verified`), and, when `expire_retry` is set, so a failed load's retry
/// deadline has passed too. Avoids sleeping in tests.
#[cfg(test)]
pub(crate) fn age_cache_entry(slug: &str, expire_retry: bool) {
    let past = std::time::Instant::now()
        .checked_sub(RECHECK_AFTER * 2)
        .expect("monotonic clock far enough from its origin");
    let mut cache = CACHE.lock().unwrap();
    let e = cache.get_mut(slug).expect("cache entry for slug");
    e.verified = past;
    if expire_retry {
        e.retry_after = e.retry_after.map(|_| past);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quote_handles_quotes_and_spaces() {
        assert_eq!(shell_quote("/a b/c"), "'/a b/c'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn normalize_script_path_cases() {
        assert_eq!(
            normalize_script_path("./.conductor/hooks/x.sh").unwrap(),
            ".conductor/hooks/x.sh"
        );
        assert!(normalize_script_path("/etc/x.sh").is_err());
        assert!(normalize_script_path("../x.sh").is_err());
        assert!(normalize_script_path("a/../../x.sh").is_err());
        assert!(normalize_script_path("").is_err());
    }

    fn entry(src: &str) -> toml::Value {
        toml::Value::Table(src.parse::<toml::Table>().unwrap())
    }

    #[test]
    fn parse_entry_rejects_run_url_and_missing_script() {
        let e = parse_entry("r", 1, &entry("on = \"*\"\nrun = \"echo hi\"")).unwrap_err();
        assert!(e.contains("`run` isn't allowed"), "{e}");
        let e = parse_entry("r", 2, &entry("on = \"*\"\nurl = \"https://x\"")).unwrap_err();
        assert!(e.contains("`url` hooks aren't allowed"), "{e}");
        let e = parse_entry("r", 3, &entry("on = \"*\"")).unwrap_err();
        assert!(e.contains("missing `script`"), "{e}");
        let e = parse_entry("r", 4, &entry("on = \"*\"\nscript = \"../x.sh\"")).unwrap_err();
        assert!(e.contains(".."), "{e}");
    }

    #[test]
    fn parse_entry_forces_repo_to_own_slug() {
        let (hook, script) = parse_entry(
            "mine",
            1,
            &entry(
                "on = \"worktree.removed\"\nscript = \"./s.sh\"\nrepo = \"other\"\ntimeout_ms = 5",
            ),
        )
        .unwrap();
        assert_eq!(hook.repo.as_deref(), Some("mine"));
        assert_eq!(hook.timeout_ms, Some(5));
        assert_eq!(script, "s.sh");
        assert!(hook.run.is_none());
    }

    #[test]
    fn declared_repo_hooks_reports_an_unresolvable_branch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        assert!(Command::new("git")
            .args(["init", "-q", path])
            .status()
            .unwrap()
            .success());
        let err = declared_repo_hooks("r", path, "main").unwrap_err();
        assert!(
            err.contains("rev-parse") || err.contains("not found"),
            "{err}"
        );
    }
}
