//! The versioned pipeline base: a tarball of conductor-ai's generic `.conductor/` files
//! attached to each release, fetched into `~/.conductor/pipeline-base/<version>/`.
//!
//! The archive holds `.conductor/<PIPELINE_DIRS>/...` plus `.conductor/pipeline-base.toml`,
//! a manifest stamped with the version and the source commit. A second asset holds its
//! SHA-256. The checksum comes from the same release, so it guards against corrupt or
//! mismatched downloads, not against a compromised release.

use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::is_pipeline_dir;
use super::pin::{compare_versions, io_err, read_pin, validate_version};

const DOWNLOAD_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const DOWNLOAD_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
use crate::error::{ConductorError, Result};

/// Env var that overrides where release assets are downloaded from.
pub const RELEASE_URL_ENV: &str = "CONDUCTOR_PIPELINE_RELEASE_URL";
pub const DEFAULT_RELEASE_URL: &str =
    "https://github.com/devinrosen/conductor-ai/releases/download";
/// The stamped manifest's path inside the archive and the cached base, relative to the root.
pub const MANIFEST_PATH: &str = ".conductor/pipeline-base.toml";
const CHECKSUM_MARKER: &str = ".sha256";
/// Upper bound on a downloaded asset, so a bad URL can't fill memory.
const MAX_DOWNLOAD_BYTES: u64 = 256 * 1024 * 1024;

/// Downloads a URL to bytes. Injected so tests need no network.
pub type Downloader<'a> = &'a dyn Fn(&str) -> Result<Vec<u8>>;

pub fn default_release_url() -> String {
    std::env::var(RELEASE_URL_ENV).unwrap_or_else(|_| DEFAULT_RELEASE_URL.to_string())
}

pub fn asset_name(version: &str) -> String {
    format!("conductor-pipeline-base-{version}.tar.gz")
}

/// `~/.conductor/pipeline-base`.
pub fn base_cache_root() -> PathBuf {
    crate::config::conductor_dir().join("pipeline-base")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedBase {
    /// The base's root, laid out like a repo root (`<path>/.conductor/...`).
    pub path: PathBuf,
    pub version: String,
    pub sha256: String,
    /// Source commit from the stamped manifest.
    pub commit: String,
    /// The oldest conductor that can run this base (`min_conductor` in the manifest), or
    /// `None` when the base names none (#3704). Checked by [`check_min_conductor`].
    pub min_conductor: Option<String>,
    /// False when the version was already cached and nothing was downloaded.
    pub fetched: bool,
}

#[derive(Debug, Deserialize)]
struct Manifest {
    version: String,
    commit: String,
    /// Optional: the oldest conductor that can run the base, as X.Y.Z (#3704).
    #[serde(default)]
    min_conductor: Option<String>,
}

fn parse_manifest(bytes: &[u8]) -> Result<Manifest> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| ConductorError::InvalidInput("pipeline base manifest is not UTF-8".into()))?;
    let manifest: Manifest = toml::from_str(text).map_err(|e| {
        ConductorError::InvalidInput(format!(
            "invalid pipeline base manifest {MANIFEST_PATH}: {e}"
        ))
    })?;
    if let Some(min) = &manifest.min_conductor {
        validate_version(min).map_err(|_| {
            ConductorError::InvalidInput(format!(
                "invalid pipeline base manifest {MANIFEST_PATH}: min_conductor '{min}' is not \
                 X.Y.Z, for example 0.29.0"
            ))
        })?;
    }
    Ok(manifest)
}

/// Refuse a base whose `min_conductor` is newer than `running` (#3704). `base_version` names
/// the base in the message. A base without the field is always accepted.
pub fn check_min_conductor_for(
    base_version: &str,
    min_conductor: Option<&str>,
    running: &str,
) -> Result<()> {
    match min_conductor {
        Some(min) if compare_versions(min, running) == std::cmp::Ordering::Greater => {
            Err(ConductorError::InvalidInput(format!(
                "pipeline base {base_version} needs conductor {min} or later, but this conductor \
                 is {running}. Upgrade it: run ./install-cli.sh in a conductor-ai checkout (or \
                 scripts/release/finish.sh when finishing a release), then retry"
            )))
        }
        _ => Ok(()),
    }
}

/// Refuse `base` when it needs a newer conductor than this binary ([`crate::build_info::VERSION`]).
/// The one check every entry point shares: run start and resume, `workflow validate`,
/// `pipeline fetch` and `pipeline bump`.
pub fn check_min_conductor(base: &FetchedBase) -> Result<()> {
    check_min_conductor_for(
        &base.version,
        base.min_conductor.as_deref(),
        crate::build_info::VERSION,
    )
}

fn cached_info(dir: &Path, version: &str) -> Option<FetchedBase> {
    let sha256 = std::fs::read_to_string(dir.join(CHECKSUM_MARKER))
        .ok()?
        .trim()
        .to_string();
    let manifest = parse_manifest(&std::fs::read(dir.join(MANIFEST_PATH)).ok()?).ok()?;
    if manifest.version != version || sha256.is_empty() {
        return None;
    }
    Some(FetchedBase {
        path: dir.to_path_buf(),
        version: version.to_string(),
        sha256,
        commit: manifest.commit,
        min_conductor: manifest.min_conductor,
        fetched: false,
    })
}

/// The cached base for `version`, if a complete one exists under `root`.
pub fn cached_base(root: &Path, version: &str) -> Option<FetchedBase> {
    validate_version(version).ok()?;
    cached_info(&root.join(version), version)
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// First whitespace-separated token of a `sha256sum`-style file, validated as 64 hex digits.
fn parse_checksum_file(bytes: &[u8]) -> Result<String> {
    let text = String::from_utf8_lossy(bytes);
    let token = text.split_whitespace().next().unwrap_or("").to_lowercase();
    if token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(token)
    } else {
        Err(ConductorError::InvalidInput(
            "the pipeline base checksum file is not a SHA-256 digest".into(),
        ))
    }
}

/// Where an archive entry is allowed to land, as a path relative to the base root, or an
/// error for anything unsafe or unexpected.
fn checked_entry_path(raw: &Path) -> Result<PathBuf> {
    let bad = |why: &str| {
        ConductorError::InvalidInput(format!(
            "refusing pipeline base archive entry '{}': {why}",
            raw.display()
        ))
    };
    let mut parts: Vec<&std::ffi::OsStr> = Vec::new();
    for comp in raw.components() {
        match comp {
            Component::Normal(p) => parts.push(p),
            Component::CurDir => {}
            Component::ParentDir => return Err(bad("contains '..'")),
            Component::RootDir | Component::Prefix(_) => return Err(bad("absolute path")),
        }
    }
    let first = parts.first().and_then(|p| p.to_str());
    let second = parts.get(1).and_then(|p| p.to_str());
    if first != Some(".conductor") {
        return Err(bad("outside .conductor/"));
    }
    let allowed = match second {
        Some("pipeline-base.toml") => parts.len() == 2,
        Some(dir) => is_pipeline_dir(dir),
        None => true,
    };
    if !allowed {
        return Err(bad("not a pipeline directory"));
    }
    Ok(parts.iter().collect())
}

/// Extract the gzipped tarball into `dest`, accepting only regular files and directories
/// under `.conductor/<PIPELINE_DIRS>` and the manifest. Returns the manifest bytes.
fn extract_safely(tarball: &[u8], dest: &Path) -> Result<Vec<u8>> {
    let gz = flate2::read::GzDecoder::new(tarball);
    let mut archive = tar::Archive::new(gz);
    let bad_archive =
        |e: std::io::Error| ConductorError::InvalidInput(format!("bad pipeline base archive: {e}"));
    let mut manifest: Option<Vec<u8>> = None;
    for entry in archive.entries().map_err(bad_archive)? {
        let mut entry = entry.map_err(bad_archive)?;
        let kind = entry.header().entry_type();
        let raw = entry.path().map_err(bad_archive)?.into_owned();
        let rel = checked_entry_path(&raw)?;
        if kind.is_dir() {
            continue;
        }
        if !kind.is_file() {
            return Err(ConductorError::InvalidInput(format!(
                "refusing pipeline base archive entry '{}': not a regular file",
                raw.display()
            )));
        }
        let mode = entry.header().mode().unwrap_or(0o644);
        let mut data = Vec::new();
        entry.read_to_end(&mut data).map_err(bad_archive)?;
        let target = dest.join(&rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| io_err("create", parent, e))?;
        }
        std::fs::write(&target, &data).map_err(|e| io_err("write", &target, e))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perm = if mode & 0o111 != 0 { 0o755 } else { 0o644 };
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(perm))
                .map_err(|e| io_err("set permissions on", &target, e))?;
        }
        #[cfg(not(unix))]
        let _ = mode;
        if rel == Path::new(MANIFEST_PATH) {
            manifest = Some(data);
        }
    }
    manifest.ok_or_else(|| {
        ConductorError::InvalidInput(format!("pipeline base archive has no {MANIFEST_PATH}"))
    })
}

/// Fetch `version` into `<root>/<version>/` unless it's already there (`force` re-fetches).
///
/// Order: download both assets, verify the SHA-256, extract into a temp dir beside the
/// target, check the manifest's version, write the checksum marker, then rename into place,
/// so an interrupted fetch never looks cached.
pub fn fetch_base(
    root: &Path,
    version: &str,
    release_url: &str,
    force: bool,
    download: Downloader<'_>,
) -> Result<FetchedBase> {
    validate_version(version)?;
    if !force {
        if let Some(cached) = cached_base(root, version) {
            return Ok(cached);
        }
    }
    let asset = asset_name(version);
    let url = format!("{}/v{version}/{asset}", release_url.trim_end_matches('/'));
    let tarball = download(&url)?;
    let expected = parse_checksum_file(&download(&format!("{url}.sha256"))?)?;
    let actual = sha256_hex(&tarball);
    if actual != expected {
        return Err(ConductorError::InvalidInput(format!(
            "checksum mismatch for {asset}: expected {expected}, got {actual}; nothing was cached"
        )));
    }

    std::fs::create_dir_all(root).map_err(|e| io_err("create", root, e))?;
    let staging = tempfile::Builder::new()
        .prefix(".fetch-")
        .tempdir_in(root)
        .map_err(|e| io_err("create a staging directory in", root, e))?;
    let manifest = parse_manifest(&extract_safely(&tarball, staging.path())?)?;
    if manifest.version != version {
        return Err(ConductorError::InvalidInput(format!(
            "{asset} contains pipeline base {}, not {version}",
            manifest.version
        )));
    }
    let marker = staging.path().join(CHECKSUM_MARKER);
    std::fs::write(&marker, format!("{actual}\n")).map_err(|e| io_err("write", &marker, e))?;

    let dest = root.join(version);
    if force && dest.exists() {
        std::fs::remove_dir_all(&dest).map_err(|e| io_err("remove the old base at", &dest, e))?;
    }
    let staged = staging.keep();
    if let Err(e) = std::fs::rename(&staged, &dest) {
        let _ = std::fs::remove_dir_all(&staged);
        // Another process may have completed the same fetch first.
        return cached_base(root, version)
            .ok_or_else(|| io_err("move the pipeline base into", &dest, e));
    }
    Ok(FetchedBase {
        path: dest,
        version: version.to_string(),
        sha256: actual,
        commit: manifest.commit,
        min_conductor: manifest.min_conductor,
        fetched: true,
    })
}

/// The cached base for the repo's pin, fetching it on first use. `Ok(None)` when the repo
/// has no pin.
pub fn ensure_base(
    repo_root: &Path,
    root: &Path,
    release_url: &str,
    download: Downloader<'_>,
) -> Result<Option<FetchedBase>> {
    match read_pin(repo_root)? {
        Some(version) => fetch_base(root, &version, release_url, false, download).map(Some),
        None => Ok(None),
    }
}

/// Env var that points the base layer at an unpacked `package-base.sh` output instead of the
/// cached release, whatever version the repo pins (#3594). For trying an unreleased base in a
/// downstream repo; never downloads and checks no release checksum.
pub const BASE_DIR_ENV: &str = "CONDUCTOR_PIPELINE_BASE_DIR";

/// The unreleased base directory [`BASE_DIR_ENV`] names, when it is set and non-empty.
/// A relative value is resolved against the current directory.
pub fn base_dir_override() -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os(BASE_DIR_ENV).filter(|v| !v.is_empty())?);
    Some(std::fs::canonicalize(&dir).unwrap_or(dir))
}

/// The manifest of an unpacked base at `dir`, or a clear error naming [`BASE_DIR_ENV`].
fn local_manifest(dir: &Path) -> Result<Manifest> {
    let hint = "unpack a `scripts/release/package-base.sh` output there with `tar -xzf`";
    if !dir.join(".conductor").is_dir() {
        return Err(ConductorError::InvalidInput(format!(
            "{BASE_DIR_ENV}={} has no .conductor/ directory; {hint}",
            dir.display()
        )));
    }
    let path = dir.join(MANIFEST_PATH);
    let bytes = std::fs::read(&path).map_err(|e| {
        ConductorError::InvalidInput(format!(
            "{BASE_DIR_ENV}={}: cannot read {MANIFEST_PATH} ({e}); {hint}",
            dir.display()
        ))
    })?;
    parse_manifest(&bytes)
}

/// Check that `dir` holds an unpacked base, without hashing it. Returns its version.
pub(crate) fn check_local_base(dir: &Path) -> Result<String> {
    local_manifest(dir).map(|m| m.version)
}

/// SHA-256 over an unpacked base's pipeline files and manifest: each file's path relative to
/// `.conductor/`, a NUL, its length, a NUL and its contents, in path order. Deterministic, so
/// a run recorded against the directory can be resumed against it while it is unchanged.
pub fn local_tree_sha256(dir: &Path) -> Result<String> {
    let mut tree = super::read_repo_tree(dir)?;
    let manifest = dir.join(MANIFEST_PATH);
    tree.insert(
        "pipeline-base.toml".to_string(),
        std::fs::read(&manifest).map_err(|e| io_err("read", &manifest, e))?,
    );
    let mut hasher = Sha256::new();
    for (rel, data) in &tree {
        hasher.update(rel.as_bytes());
        hasher.update([0u8]);
        hasher.update(data.len().to_string().as_bytes());
        hasher.update([0u8]);
        hasher.update(data);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// An unpacked, unreleased base at `dir` (a `package-base.sh` tarball extracted there), read
/// as a [`FetchedBase`]: the manifest's version and commit, and [`local_tree_sha256`] as the
/// checksum. A missing directory or manifest is an error, never a silent fallback.
pub fn local_base(dir: &Path) -> Result<FetchedBase> {
    let manifest = local_manifest(dir)?;
    Ok(FetchedBase {
        path: dir.to_path_buf(),
        version: manifest.version,
        sha256: local_tree_sha256(dir)?,
        commit: manifest.commit,
        min_conductor: manifest.min_conductor,
        fetched: false,
    })
}

/// Download over HTTP(S). A 404 means the release has no base asset.
pub fn http_download(url: &str) -> Result<Vec<u8>> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(DOWNLOAD_CONNECT_TIMEOUT)
        .timeout_read(DOWNLOAD_READ_TIMEOUT)
        .build();
    let resp = match agent.get(url).call() {
        Ok(r) => r,
        Err(ureq::Error::Status(404, _)) => {
            return Err(ConductorError::InvalidInput(format!(
                "no pipeline base asset at {url}: that conductor-ai version is unreleased, or \
                 was released before 0.24.0"
            )))
        }
        Err(e) => {
            return Err(ConductorError::InvalidInput(format!(
                "failed to download {url}: {e}"
            )))
        }
    };
    let mut buf = Vec::new();
    resp.into_reader()
        .take(MAX_DOWNLOAD_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| ConductorError::InvalidInput(format!("failed to read {url}: {e}")))?;
    if buf.len() as u64 > MAX_DOWNLOAD_BYTES {
        return Err(ConductorError::InvalidInput(format!(
            "{url} is larger than {MAX_DOWNLOAD_BYTES} bytes"
        )));
    }
    Ok(buf)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::Cell;

    /// A raw tar entry, bypassing the builder's path checks so tests can craft bad ones.
    pub(crate) fn tarball(entries: &[(&str, &[u8], u8)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (path, data, kind) in entries {
            let mut header = [0u8; 512];
            header[..path.len()].copy_from_slice(path.as_bytes());
            header[100..107].copy_from_slice(b"0000755");
            let size = format!("{:011o}", data.len());
            header[124..135].copy_from_slice(size.as_bytes());
            header[156] = *kind;
            header[257..263].copy_from_slice(b"ustar\0");
            header[263..265].copy_from_slice(b"00");
            header[148..156].copy_from_slice(b"        ");
            let sum: u32 = header.iter().map(|b| *b as u32).sum();
            header[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
            header[155] = b' ';
            out.extend_from_slice(&header);
            out.extend_from_slice(data);
            out.resize(out.len().div_ceil(512) * 512, 0);
        }
        out.extend_from_slice(&[0u8; 1024]);
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, &out).unwrap();
        gz.finish().unwrap()
    }

    pub(crate) fn good_tarball(version: &str) -> Vec<u8> {
        good_tarball_requiring(version, None)
    }

    /// [`good_tarball`] whose manifest names `min_conductor` when given.
    pub(crate) fn good_tarball_requiring(version: &str, min_conductor: Option<&str>) -> Vec<u8> {
        let mut manifest = format!("version = \"{version}\"\ncommit = \"abc123\"\n");
        if let Some(min) = min_conductor {
            manifest.push_str(&format!("min_conductor = \"{min}\"\n"));
        }
        tarball(&[
            (".conductor/pipeline-base.toml", manifest.as_bytes(), b'0'),
            (
                ".conductor/scripts/verify.sh",
                b"#!/bin/bash\necho hi\n",
                b'0',
            ),
            (".conductor/workflows/x.wf", b"workflow x {}\n", b'0'),
        ])
    }

    /// A downloader serving `tar` and its (possibly wrong) checksum.
    pub(crate) fn serve<'a>(
        tar: &'a [u8],
        sum: String,
        calls: &'a Cell<usize>,
    ) -> impl Fn(&str) -> Result<Vec<u8>> + 'a {
        move |url: &str| {
            calls.set(calls.get() + 1);
            if url.ends_with(".sha256") {
                Ok(format!("{sum}  conductor-pipeline-base.tar.gz\n").into_bytes())
            } else {
                Ok(tar.to_vec())
            }
        }
    }

    #[test]
    fn fetch_verifies_extracts_and_caches() {
        let root = tempfile::tempdir().unwrap();
        let tar = good_tarball("0.24.0");
        let calls = Cell::new(0);
        let dl = serve(&tar, sha256_hex(&tar), &calls);
        let got = fetch_base(root.path(), "0.24.0", "http://x/dl", false, &dl).unwrap();
        assert!(got.fetched);
        assert_eq!(got.commit, "abc123");
        assert_eq!(got.sha256, sha256_hex(&tar));
        assert_eq!(got.path, root.path().join("0.24.0"));
        assert!(got.path.join(".conductor/scripts/verify.sh").is_file());
        assert!(got.path.join(".sha256").is_file());
        // Only the final directory remains: no staging leftovers.
        let names: Vec<_> = std::fs::read_dir(root.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["0.24.0".to_string()]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(got.path.join(".conductor/scripts/verify.sh"))
                .unwrap()
                .permissions()
                .mode();
            assert!(mode & 0o111 != 0);
        }
    }

    #[test]
    fn second_fetch_uses_the_cache_without_network() {
        let root = tempfile::tempdir().unwrap();
        let tar = good_tarball("0.24.0");
        let calls = Cell::new(0);
        let dl = serve(&tar, sha256_hex(&tar), &calls);
        fetch_base(root.path(), "0.24.0", "http://x", false, &dl).unwrap();
        let never = |_: &str| -> Result<Vec<u8>> { panic!("network used") };
        let again = fetch_base(root.path(), "0.24.0", "http://x", false, &never).unwrap();
        assert!(!again.fetched);
        assert_eq!(again.commit, "abc123");
    }

    #[test]
    fn checksum_mismatch_caches_nothing() {
        let root = tempfile::tempdir().unwrap();
        let tar = good_tarball("0.24.0");
        let calls = Cell::new(0);
        let dl = serve(&tar, "0".repeat(64), &calls);
        let err = fetch_base(root.path(), "0.24.0", "http://x", false, &dl).unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"), "{err}");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
        assert!(cached_base(root.path(), "0.24.0").is_none());
    }

    #[test]
    fn manifest_version_mismatch_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let tar = good_tarball("0.23.0");
        let calls = Cell::new(0);
        let dl = serve(&tar, sha256_hex(&tar), &calls);
        let err = fetch_base(root.path(), "0.24.0", "http://x", false, &dl).unwrap_err();
        assert!(err.to_string().contains("not 0.24.0"), "{err}");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn unsafe_entries_are_refused() {
        let manifest: &[u8] = b"version = \"0.24.0\"\ncommit = \"c\"\n";
        type Entry<'a> = (&'a str, &'a [u8], u8);
        let cases: Vec<(&str, Vec<Entry>)> = vec![
            ("..", vec![(".conductor/scripts/../../evil", b"x", b'0')]),
            ("absolute", vec![("/etc/evil", b"x", b'0')]),
            ("outside", vec![("other/file", b"x", b'0')]),
            ("dir", vec![(".conductor/secrets/key", b"x", b'0')]),
            ("symlink", vec![(".conductor/scripts/link", b"", b'2')]),
            ("hardlink", vec![(".conductor/scripts/link", b"", b'1')]),
        ];
        for (name, mut entries) in cases {
            entries.push((".conductor/pipeline-base.toml", manifest, b'0'));
            let root = tempfile::tempdir().unwrap();
            let tar = tarball(&entries);
            let calls = Cell::new(0);
            let dl = serve(&tar, sha256_hex(&tar), &calls);
            let err = fetch_base(root.path(), "0.24.0", "http://x", false, &dl).unwrap_err();
            assert!(err.to_string().contains("refusing"), "{name}: {err}");
            assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0, "{name}");
        }
    }

    #[test]
    fn force_replaces_the_cached_base() {
        let root = tempfile::tempdir().unwrap();
        let tar = good_tarball("0.24.0");
        let calls = Cell::new(0);
        let dl = serve(&tar, sha256_hex(&tar), &calls);
        fetch_base(root.path(), "0.24.0", "http://x", false, &dl).unwrap();
        std::fs::write(
            root.path().join("0.24.0/.conductor/scripts/verify.sh"),
            "local",
        )
        .unwrap();
        let again = fetch_base(root.path(), "0.24.0", "http://x", true, &dl).unwrap();
        assert!(again.fetched);
        let text = std::fs::read_to_string(root.path().join("0.24.0/.conductor/scripts/verify.sh"))
            .unwrap();
        assert!(text.contains("echo hi"));
    }

    #[test]
    fn leftover_staging_dir_is_not_cached() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".fetch-abc/.conductor")).unwrap();
        assert!(cached_base(root.path(), "0.24.0").is_none());
        // A version dir without the checksum marker doesn't count either.
        std::fs::create_dir_all(root.path().join("0.24.0/.conductor")).unwrap();
        assert!(cached_base(root.path(), "0.24.0").is_none());
    }

    #[test]
    fn bad_version_never_touches_disk_or_network() {
        let root = tempfile::tempdir().unwrap();
        let never = |_: &str| -> Result<Vec<u8>> { panic!("network used") };
        assert!(fetch_base(root.path(), "../x", "http://x", false, &never).is_err());
    }

    #[test]
    fn download_urls_use_the_v_tag_and_asset_name() {
        let root = tempfile::tempdir().unwrap();
        let seen = std::cell::RefCell::new(Vec::new());
        let dl = |url: &str| -> Result<Vec<u8>> {
            seen.borrow_mut().push(url.to_string());
            Err(ConductorError::InvalidInput("stop".into()))
        };
        let _ = fetch_base(root.path(), "0.24.0", "http://x/dl/", false, &dl);
        assert_eq!(
            seen.borrow()[0],
            "http://x/dl/v0.24.0/conductor-pipeline-base-0.24.0.tar.gz"
        );
    }

    /// An unpacked base laid out like `package-base.sh` output, extracted.
    pub(crate) fn unpacked_base(version: &str, files: &[(&str, &str)]) -> tempfile::TempDir {
        unpacked_base_requiring(version, None, files)
    }

    /// [`unpacked_base`] whose manifest names `min_conductor` when given.
    pub(crate) fn unpacked_base_requiring(
        version: &str,
        min_conductor: Option<&str>,
        files: &[(&str, &str)],
    ) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let write = |rel: &str, content: &str| {
            let p = dir.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, content).unwrap();
        };
        let mut manifest = format!("version = \"{version}\"\ncommit = \"deadbeef\"\n");
        if let Some(min) = min_conductor {
            manifest.push_str(&format!("min_conductor = \"{min}\"\n"));
        }
        write(MANIFEST_PATH, &manifest);
        for (rel, content) in files {
            write(&format!(".conductor/{rel}"), content);
        }
        dir
    }

    #[test]
    fn local_base_reads_the_manifest_and_hashes_the_tree() {
        let dir = unpacked_base("0.27.7", &[("workflows/x.wf", "a"), ("scripts/s.sh", "b")]);
        let got = local_base(dir.path()).unwrap();
        assert_eq!(got.version, "0.27.7");
        assert_eq!(got.commit, "deadbeef");
        assert!(!got.fetched);
        assert_eq!(got.path, dir.path());
        assert_eq!(got.sha256.len(), 64);
        // Stable across reads.
        assert_eq!(local_base(dir.path()).unwrap().sha256, got.sha256);
        // A changed file changes it.
        std::fs::write(dir.path().join(".conductor/workflows/x.wf"), "changed").unwrap();
        assert_ne!(local_base(dir.path()).unwrap().sha256, got.sha256);
    }

    #[test]
    fn local_base_without_a_manifest_names_the_env_var() {
        let dir = tempfile::tempdir().unwrap();
        let err = local_base(dir.path()).unwrap_err().to_string();
        assert!(err.contains(BASE_DIR_ENV), "{err}");
        std::fs::create_dir_all(dir.path().join(".conductor/workflows")).unwrap();
        let err = local_base(dir.path()).unwrap_err().to_string();
        assert!(err.contains(MANIFEST_PATH), "{err}");
        assert!(err.contains("package-base.sh"), "{err}");
    }

    #[test]
    fn min_conductor_absent_equal_or_older_is_accepted() {
        assert!(check_min_conductor_for("0.29.0", None, "0.28.0").is_ok());
        assert!(check_min_conductor_for("0.29.0", Some("0.28.0"), "0.28.0").is_ok());
        assert!(check_min_conductor_for("0.29.0", Some("0.27.9"), "0.28.0").is_ok());
        assert!(check_min_conductor_for("0.29.0", Some("0.9.0"), "0.28.0").is_ok());
    }

    #[test]
    fn newer_min_conductor_is_refused_naming_both_versions() {
        let err = check_min_conductor_for("0.30.0", Some("0.29.1"), "0.29.0")
            .unwrap_err()
            .to_string();
        assert!(err.contains("pipeline base 0.30.0"), "{err}");
        assert!(err.contains("0.29.1"), "{err}");
        assert!(err.contains("0.29.0"), "{err}");
        assert!(err.contains("./install-cli.sh"), "{err}");
        assert!(err.contains("finish.sh"), "{err}");
        // Numeric, not lexical: 0.10.0 is newer than 0.9.0.
        assert!(check_min_conductor_for("0.30.0", Some("0.10.0"), "0.9.0").is_err());
    }

    #[test]
    fn check_min_conductor_compares_with_this_binary() {
        let mut base = FetchedBase {
            path: PathBuf::from("/x"),
            version: "1.0.0".into(),
            sha256: String::new(),
            commit: String::new(),
            min_conductor: None,
            fetched: false,
        };
        assert!(check_min_conductor(&base).is_ok());
        base.min_conductor = Some(crate::build_info::VERSION.to_string());
        assert!(check_min_conductor(&base).is_ok());
        base.min_conductor = Some("999.0.0".into());
        let err = check_min_conductor(&base).unwrap_err().to_string();
        assert!(err.contains("999.0.0"), "{err}");
        assert!(err.contains(crate::build_info::VERSION), "{err}");
    }

    #[test]
    fn invalid_min_conductor_is_a_manifest_error() {
        let err =
            parse_manifest(b"version = \"0.29.0\"\ncommit = \"c\"\nmin_conductor = \"1.2\"\n")
                .unwrap_err()
                .to_string();
        assert!(err.contains("min_conductor"), "{err}");
        assert!(err.contains(MANIFEST_PATH), "{err}");
        let dir = unpacked_base_requiring("0.29.0", Some("latest"), &[("workflows/x.wf", "a")]);
        let err = local_base(dir.path()).unwrap_err().to_string();
        assert!(err.contains("min_conductor"), "{err}");
    }

    #[test]
    fn manifest_reads_min_conductor() {
        let m =
            parse_manifest(b"version = \"0.29.0\"\ncommit = \"c\"\nmin_conductor = \"0.28.1\"\n")
                .unwrap();
        assert_eq!(m.min_conductor.as_deref(), Some("0.28.1"));
        let m = parse_manifest(b"version = \"0.29.0\"\ncommit = \"c\"\n").unwrap();
        assert_eq!(m.min_conductor, None);
        let dir = unpacked_base_requiring("0.29.0", Some("0.28.1"), &[("workflows/x.wf", "a")]);
        assert_eq!(
            local_base(dir.path()).unwrap().min_conductor.as_deref(),
            Some("0.28.1")
        );
    }

    #[test]
    fn fetch_caches_a_base_that_needs_a_newer_conductor() {
        let root = tempfile::tempdir().unwrap();
        let tar = good_tarball_requiring("0.24.0", Some("999.0.0"));
        let calls = Cell::new(0);
        let dl = serve(&tar, sha256_hex(&tar), &calls);
        let got = fetch_base(root.path(), "0.24.0", "http://x/dl", false, &dl).unwrap();
        assert_eq!(got.min_conductor.as_deref(), Some("999.0.0"));
        assert!(got.path.join(".conductor/scripts/verify.sh").is_file());
        assert!(check_min_conductor(&got).is_err());
        // The cached copy carries the field too, so a re-fetch is refused the same way.
        let cached = cached_base(root.path(), "0.24.0").unwrap();
        assert_eq!(cached.min_conductor.as_deref(), Some("999.0.0"));
        assert!(check_min_conductor(&cached).is_err());
    }

    #[test]
    fn ensure_base_is_none_without_a_pin() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join(".conductor")).unwrap();
        let root = tempfile::tempdir().unwrap();
        let never = |_: &str| -> Result<Vec<u8>> { panic!("network used") };
        assert!(ensure_base(repo.path(), root.path(), "http://x", &never)
            .unwrap()
            .is_none());
    }
}
