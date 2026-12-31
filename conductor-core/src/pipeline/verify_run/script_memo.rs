//! Keeping a pass of `pipeline script tests` for the next round (#4696).
//!
//! A stage is skipped only when none of its files changed since it passed ([`super::memo`],
//! #4116). This keeps one check apart: a pass of the script tests in a test stage that failed
//! for another reason (a Rust test) stands for the next round when nothing the tests read has
//! changed since. That is a [`key`] over:
//!
//! - conductor's version and the selection of test files;
//! - every file git lists under `.conductor/` and `pipeline/`, tracked or untracked (ignored ones
//!   aside), by path and content;
//! - the other repo files the test files name through `$REPO_ROOT/` ([`named_paths`]): a file by
//!   its content, a directory by the files directly in it without `*.rs` (the binary stands for
//!   the Rust sources), a missing one as missing;
//! - the conductor binary the tests run, by content, with what a build embeds of the commit
//!   masked ([`masked_hash`]): the short HEAD sha and the commit time conductor-cli's build
//!   script puts in, the ELF GNU build ID and the Mach-O `LC_UUID`. A change of the binary's
//!   code runs them again; a change of test code only, which builds the same binary, doesn't.
//!
//! The pass is kept in the test stage's record as a [`ScriptTestsMemo`], with the commit the
//! tests ran on, and [`find`] looks for one with the same key. Anything that can't be read (a
//! file, git, the binary, the memo) gives no key or no memo, and the tests run.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::memo::{part, short};
use super::script_select::Selection;
use super::store::Store;
use crate::pipeline::verify_config::Stage;

/// A pass of `pipeline script tests` that may stand for the next round.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptTestsMemo {
    /// The commit the tests really ran on; a reuse carries it forward.
    pub passed_on: String,
    /// [`key`] when they passed.
    pub key: String,
    /// The check's summary when they ran, without a reuse prefix.
    pub summary: String,
}

/// The variable run.sh takes the tests' conductor from.
pub const CONDUCTOR_ENV: &str = "VERIFY_CONFIG_CONDUCTOR";

/// The conductor the tests run.
#[derive(Debug, Clone)]
pub struct Binary {
    /// Its canonical path.
    pub path: PathBuf,
    /// Whether verify found it itself and passes it to run.sh as [`CONDUCTOR_ENV`]; not when
    /// the caller's [`CONDUCTOR_ENV`] named it, which run.sh gets unchanged.
    pub set_env: bool,
}

/// What the tests read, as explicit inputs so tests needn't set the process environment.
#[derive(Debug, Clone)]
pub struct KeyInputs {
    /// The repo or worktree root.
    pub repo: PathBuf,
    /// Conductor's own version.
    pub version: String,
    /// The test files run.sh is given.
    pub selection: Selection,
    /// The conductor binary the tests run (`VERIFY_CONFIG_CONDUCTOR`).
    pub binary: PathBuf,
}

/// The hash of what the tests read; `None` when any of it can't be read.
pub fn key(inputs: &KeyInputs) -> Option<String> {
    let repo = inputs.repo.as_path();
    let mut h = Sha256::new();
    part(&mut h, "version", inputs.version.as_bytes());
    match &inputs.selection {
        Selection::Files { files, .. } => part(&mut h, "selection", files.join("\n").as_bytes()),
        Selection::All { .. } => part(&mut h, "selection (all)", b""),
    }
    let listed = listed_files(repo)?;
    part(&mut h, "listed", listed.len().to_string().as_bytes());
    for rel in &listed {
        match std::fs::read(repo.join(rel)) {
            Ok(bytes) => part(&mut h, &format!("file {rel}"), &bytes),
            // Listed by the index, gone from the tree: deleted and not staged.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                part(&mut h, &format!("file {rel} (deleted)"), b"")
            }
            Err(_) => return None,
        }
    }
    for rel in named_paths(repo)? {
        named_part(&mut h, repo, &rel)?;
    }
    let (sha, time) = build_identity(repo)?;
    let bytes = std::fs::read(&inputs.binary).ok()?;
    part(
        &mut h,
        "binary",
        masked_hash(bytes, &[sha.as_str(), time.as_str()]).as_bytes(),
    );
    Some(hex(h.finalize().as_slice()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The files git lists under `.conductor/` and `pipeline/`, tracked or untracked (ignored ones
/// aside), sorted; `None` when git fails.
pub fn listed_files(repo: &Path) -> Option<Vec<String>> {
    let out = std::process::Command::new("git")
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
            ".conductor",
            "pipeline",
        ])
        .current_dir(repo)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    let set: BTreeSet<String> = text
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect();
    Some(set.into_iter().collect())
}

/// Whether `rel` is under `.conductor/` or `pipeline/`, which [`listed_files`] covers.
fn listed_dir(rel: &str) -> bool {
    [".conductor", "pipeline"]
        .iter()
        .any(|d| rel == *d || rel.starts_with(&format!("{d}/")))
}

/// The repo paths the `.conductor/tests/*.sh` files name through `$REPO_ROOT/` (or
/// `${REPO_ROOT}/`, `"$REPO_ROOT"/`) outside `.conductor/` and `pipeline/`, without a trailing
/// `/`, sorted. A path is cut at the first character that can't be in one (a `$`, a quote), so
/// `$REPO_ROOT/scripts/$name` names `scripts`. `None` when the tests can't be read.
pub fn named_paths(repo: &Path) -> Option<BTreeSet<String>> {
    let dir = repo.join(".conductor/tests");
    let mut out = BTreeSet::new();
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(out),
        Err(_) => return None,
    };
    let mut files: Vec<PathBuf> = Vec::new();
    for e in entries {
        let p = e.ok()?.path();
        if p.is_file() && p.extension() == Some(OsStr::new("sh")) {
            files.push(p);
        }
    }
    for p in files {
        let text = std::fs::read_to_string(&p).ok()?;
        for rel in paths_named_in(&text) {
            if !listed_dir(&rel) {
                out.insert(rel);
            }
        }
    }
    Some(out)
}

/// The paths after each `$REPO_ROOT/` of `text`.
fn paths_named_in(text: &str) -> Vec<String> {
    const FORMS: [&str; 3] = ["$REPO_ROOT/", "${REPO_ROOT}/", "\"$REPO_ROOT\"/"];
    let mut out = Vec::new();
    for form in FORMS {
        let mut rest = text;
        while let Some(i) = rest.find(form) {
            rest = &rest[i + form.len()..];
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-')))
                .unwrap_or(rest.len());
            let p = rest[..end].trim_end_matches('/');
            if !p.is_empty() && p != "." && !p.split('/').any(|c| c == "..") {
                out.push(p.to_string());
            }
        }
    }
    out
}

/// One named path's part: a file's bytes, a directory's files directly in it without `*.rs`,
/// or missing. `None` when it can't be read.
fn named_part(h: &mut Sha256, repo: &Path, rel: &str) -> Option<()> {
    let p = repo.join(rel);
    match std::fs::metadata(&p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            part(h, &format!("named {rel} (missing)"), b"");
        }
        Err(_) => return None,
        Ok(m) if m.is_dir() => {
            let mut names: Vec<(String, PathBuf)> = Vec::new();
            for e in std::fs::read_dir(&p).ok()? {
                let path = e.ok()?.path();
                if path.is_file() && path.extension() != Some(OsStr::new("rs")) {
                    let name = path.file_name()?.to_string_lossy().into_owned();
                    names.push((name, path));
                }
            }
            names.sort();
            part(
                h,
                &format!("named {rel}/"),
                names.len().to_string().as_bytes(),
            );
            for (name, path) in names {
                part(
                    h,
                    &format!("named {rel}/{name}"),
                    &std::fs::read(path).ok()?,
                );
            }
        }
        Ok(_) => part(h, &format!("named {rel}"), &std::fs::read(&p).ok()?),
    }
    Some(())
}

/// What a build of conductor embeds of the commit (build-support/git_info.rs): `git rev-parse
/// --short HEAD` and `git log -1 --format=%cI`. `None` when git fails.
pub fn build_identity(repo: &Path) -> Option<(String, String)> {
    let sha = super::git_out(repo, &["rev-parse", "--short", "HEAD"])?;
    let time = super::git_out(repo, &["log", "-1", "--format=%cI"])?;
    Some((sha, time))
}

/// The sha256 of a binary with what changes on every commit masked: every occurrence of each of
/// `needles` (the short sha and the commit time; empty ones are ignored), the ELF GNU build ID
/// and the Mach-O `LC_UUID`, each replaced by zero bytes of the same length. A scan that finds
/// nothing masks nothing, so the hashes differ and the tests run, never the other way.
pub fn masked_hash(mut bytes: Vec<u8>, needles: &[&str]) -> String {
    for needle in needles
        .iter()
        .map(|n| n.as_bytes())
        .filter(|n| !n.is_empty())
    {
        mask_all(&mut bytes, needle);
    }
    mask_elf_build_id(&mut bytes);
    mask_macho_uuid(&mut bytes);
    hex(Sha256::digest(&bytes).as_slice())
}

fn mask_all(bytes: &mut [u8], needle: &[u8]) {
    let n = needle.len();
    let mut i = 0;
    while i + n <= bytes.len() {
        if &bytes[i..i + n] == needle {
            bytes[i..i + n].fill(0);
            i += n;
        } else {
            i += 1;
        }
    }
}

fn u32_le(bytes: &[u8], at: usize) -> Option<u32> {
    let b = bytes.get(at..at + 4)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// Blank the description of each GNU build-ID note of a little-endian ELF file: a note header
/// `namesz = 4, descsz, type = 3 (NT_GNU_BUILD_ID)`, then `"GNU\0"`, then `descsz` bytes.
fn mask_elf_build_id(bytes: &mut [u8]) {
    if !bytes.starts_with(b"\x7fELF") || bytes.get(5) != Some(&1) {
        return;
    }
    const NAME: &[u8] = b"GNU\0";
    let mut i = 12;
    while i + NAME.len() <= bytes.len() {
        if &bytes[i..i + NAME.len()] == NAME
            && u32_le(bytes, i - 12) == Some(4)
            && u32_le(bytes, i - 4) == Some(3)
        {
            let desc = u32_le(bytes, i - 8).unwrap_or(0) as usize;
            let start = i + NAME.len();
            if (1..=64).contains(&desc) && start + desc <= bytes.len() {
                bytes[start..start + desc].fill(0);
                i = start + desc;
                continue;
            }
        }
        i += 1;
    }
}

/// Blank the `LC_UUID` of a 64-bit little-endian Mach-O file (magic `0xfeedfacf`): its load
/// commands follow the 32-byte header, `ncmds` at offset 16; the command is `0x1b`, size 24,
/// with the 16 bytes of the UUID after its 8-byte header.
fn mask_macho_uuid(bytes: &mut [u8]) {
    if u32_le(bytes, 0) != Some(0xfeed_facf) {
        return;
    }
    let Some(ncmds) = u32_le(bytes, 16) else {
        return;
    };
    let mut at = 32usize;
    for _ in 0..ncmds {
        let (Some(cmd), Some(size)) = (u32_le(bytes, at), u32_le(bytes, at + 4)) else {
            return;
        };
        if cmd == 0x1b && size == 24 && at + 24 <= bytes.len() {
            bytes[at + 8..at + 24].fill(0);
        }
        if size < 8 {
            return;
        }
        at += size as usize;
    }
}

/// The newest memo in the test stage's records with this key. A memo that can't be read is
/// skipped, with a warning through `warn`; an unreadable record is skipped by
/// [`Store::records`].
pub fn find(store: &Store, key: &str, mut warn: impl FnMut(&str)) -> Option<ScriptTestsMemo> {
    for (sha, rec) in store.records(Stage::Test) {
        let Some(raw) = rec.script_tests else {
            continue;
        };
        match serde_json::from_value::<ScriptTestsMemo>(raw) {
            Ok(m) if m.key == key => return Some(m),
            Ok(_) => {}
            Err(e) => warn(&format!(
                "a remembered pass of the pipeline script tests can't be read ({} test record: {e}); they run",
                short(&sha)
            )),
        }
    }
    None
}

/// A memo as the record's raw field.
pub fn to_value(memo: &ScriptTestsMemo) -> Option<Value> {
    serde_json::to_value(memo).ok()
}

/// The start of a reused pass's summary.
pub fn reuse_prefix(passed_on: &str) -> String {
    format!(
        "passed at {}, what the tests read unchanged; ",
        short(passed_on)
    )
}

/// The executable cargo built for the bin target `bin`: the last `compiler-artifact` line of
/// `cargo build --message-format=json…` output whose target is that bin and has one.
pub fn artifact_executable(stdout: &str, bin: &str) -> Option<PathBuf> {
    stdout
        .lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find_map(|v| {
            let target = v.get("target")?;
            let is_bin = target
                .get("kind")
                .and_then(Value::as_array)
                .is_some_and(|k| k.iter().any(|x| x.as_str() == Some("bin")));
            let ours = v.get("reason").and_then(Value::as_str) == Some("compiler-artifact")
                && target.get("name").and_then(Value::as_str) == Some(bin)
                && is_bin;
            if !ours {
                return None;
            }
            v.get("executable")
                .and_then(Value::as_str)
                .map(PathBuf::from)
        })
}

/// The `--bin` value of `cargo build` arguments.
pub fn bin_name(args: &[String]) -> Option<&str> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--bin" {
            return it.next().map(String::as_str);
        }
        if let Some(v) = a.strip_prefix("--bin=") {
            return Some(v);
        }
    }
    None
}

/// `name` on `path` (a `PATH` value): the first executable file of that name.
pub fn on_path(path: &OsStr, name: &str) -> Option<PathBuf> {
    std::env::split_paths(path)
        .map(|d| d.join(name))
        .find(|p| is_executable(p))
}

fn is_executable(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        p.is_file()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::verify_run::result::{Common, Recorder, StageStatus};

    struct Repo {
        _dir: tempfile::TempDir,
        root: PathBuf,
        binary: PathBuf,
    }

    impl Repo {
        fn new() -> Repo {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("repo");
            std::fs::create_dir_all(&root).unwrap();
            let binary = dir.path().join("conductor");
            std::fs::write(&binary, b"\x7fELF binary").unwrap();
            let r = Repo {
                _dir: dir,
                root,
                binary,
            };
            r.git(&["init", "-q", "-b", "main"]);
            r.write(".conductor/scripts/a.sh", "echo a\n");
            r.write(
                ".conductor/tests/test-a.sh",
                "bash \"$REPO_ROOT/scripts/x.sh\"\nls \"${REPO_ROOT}/tools/\"\ncat \"$REPO_ROOT/.conductor/x\"\n",
            );
            r.write("pipeline/base.toml", "version = \"1\"\n");
            r.write("scripts/x.sh", "echo x\n");
            r.write("tools/run.sh", "echo t\n");
            r.write("tools/lib.rs", "fn f() {}\n");
            r.write("src/main.rs", "fn main() {}\n");
            r.git(&["add", "-A"]);
            r.git(&["commit", "-q", "-m", "init"]);
            r
        }

        fn git(&self, args: &[&str]) -> String {
            let out = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.com",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(args)
                .current_dir(&self.root)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        }

        fn write(&self, rel: &str, text: &str) {
            let p = self.root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }

        fn inputs(&self) -> KeyInputs {
            KeyInputs {
                repo: self.root.clone(),
                version: "1.0.0".to_string(),
                selection: Selection::All {
                    reason: "r".to_string(),
                },
                binary: self.binary.clone(),
            }
        }

        fn key(&self) -> String {
            key(&self.inputs()).expect("a key")
        }
    }

    fn elf_with(id: &[u8; 20], sha: &str, time: &str, code: &[u8]) -> Vec<u8> {
        let mut b = b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0".to_vec();
        b.extend_from_slice(code);
        b.extend_from_slice(&4u32.to_le_bytes());
        b.extend_from_slice(&20u32.to_le_bytes());
        b.extend_from_slice(&3u32.to_le_bytes());
        b.extend_from_slice(b"GNU\0");
        b.extend_from_slice(id);
        b.extend_from_slice(b"version 1.0 (");
        b.extend_from_slice(sha.as_bytes());
        b.extend_from_slice(b") ");
        b.extend_from_slice(time.as_bytes());
        b
    }

    #[test]
    fn masking_hides_the_sha_the_commit_time_and_the_build_id_only() {
        let a = elf_with(&[1; 20], "abc1234", "2026-01-01T00:00:00Z", b"code");
        let b = elf_with(&[2; 20], "def5678", "2026-02-02T11:11:11Z", b"code");
        assert_eq!(
            masked_hash(a.clone(), &["abc1234", "2026-01-01T00:00:00Z"]),
            masked_hash(b.clone(), &["def5678", "2026-02-02T11:11:11Z"])
        );
        // Unmasked, they differ; so does other code.
        assert_ne!(masked_hash(a.clone(), &[]), masked_hash(b, &[]));
        let c = elf_with(&[1; 20], "abc1234", "2026-01-01T00:00:00Z", b"CODE");
        assert_ne!(
            masked_hash(a, &["abc1234", "2026-01-01T00:00:00Z"]),
            masked_hash(c, &["abc1234", "2026-01-01T00:00:00Z"])
        );
    }

    #[test]
    fn masking_hides_a_mach_o_uuid() {
        fn macho(uuid: u8, code: &[u8]) -> Vec<u8> {
            let mut b = Vec::new();
            b.extend_from_slice(&0xfeed_facfu32.to_le_bytes());
            b.extend_from_slice(&[0; 12]);
            b.extend_from_slice(&1u32.to_le_bytes()); // ncmds
            b.extend_from_slice(&24u32.to_le_bytes()); // sizeofcmds
            b.extend_from_slice(&[0; 8]);
            b.extend_from_slice(&0x1bu32.to_le_bytes());
            b.extend_from_slice(&24u32.to_le_bytes());
            b.extend_from_slice(&[uuid; 16]);
            b.extend_from_slice(code);
            b
        }
        assert_eq!(
            masked_hash(macho(1, b"x"), &[]),
            masked_hash(macho(2, b"x"), &[])
        );
        assert_ne!(
            masked_hash(macho(1, b"x"), &[]),
            masked_hash(macho(1, b"y"), &[])
        );
    }

    #[test]
    fn the_key_holds_while_nothing_the_tests_read_changes() {
        let r = Repo::new();
        let k = r.key();
        assert_eq!(k, r.key());
        // A Rust source, a file outside every listed path, a .rs file of a named directory.
        r.write("src/main.rs", "fn main() { let _ = 1; }\n");
        r.write("README.md", "# r\n");
        r.write("tools/lib.rs", "fn g() {}\n");
        r.git(&["add", "-A"]);
        r.git(&["commit", "-q", "-m", "rust only"]);
        // The binary's commit sha and time differ now, but this one doesn't embed them.
        assert_eq!(k, r.key());
    }

    #[test]
    fn the_key_changes_with_each_input_the_tests_read() {
        let r = Repo::new();
        let mut k = r.key();
        let mut changed = |what: &str, r: &Repo| {
            let now = r.key();
            assert_ne!(now, k, "{what} didn't change the key");
            k = now;
        };
        r.write(".conductor/scripts/a.sh", "echo b\n");
        changed("a script", &r);
        r.write(".conductor/tests/test-b.sh", "echo new\n");
        changed("an untracked test file", &r);
        r.write("pipeline/base.toml", "version = \"2\"\n");
        changed("a pipeline file", &r);
        r.write("scripts/x.sh", "echo y\n");
        changed("a file a test names", &r);
        r.write("tools/new.sh", "echo n\n");
        changed("a file in a directory a test names", &r);
        std::fs::write(&r.binary, b"\x7fELF other").unwrap();
        changed("the binary", &r);
        std::fs::remove_file(r.root.join(".conductor/scripts/a.sh")).unwrap();
        changed("a deleted tracked file", &r);
        let mut i = r.inputs();
        i.version = "1.0.1".to_string();
        assert_ne!(key(&i), Some(k.clone()), "the version");
        let mut i = r.inputs();
        i.selection = Selection::Files {
            files: vec!["test-a.sh".to_string()],
            total: 2,
            why: Vec::new(),
        };
        assert_ne!(key(&i), Some(k), "the selection");
    }

    #[test]
    fn no_key_when_something_cant_be_read() {
        let r = Repo::new();
        let mut i = r.inputs();
        i.binary = r.root.join("no-such-binary");
        assert_eq!(key(&i), None, "a missing binary");
        let mut i = r.inputs();
        i.repo = r.root.join("no-such-dir");
        assert_eq!(key(&i), None, "git can't run there");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let p = r.root.join(".conductor/scripts/a.sh");
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).unwrap();
            // Root reads it anyway; then there is nothing to show.
            if std::fs::read(&p).is_err() {
                assert_eq!(key(&r.inputs()), None, "an unreadable listed file");
            }
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
    }

    #[test]
    fn named_paths_are_cut_at_a_variable_and_leave_out_the_listed_dirs() {
        let got = paths_named_in(
            "\"$REPO_ROOT/scripts/$name\" ${REPO_ROOT}/a/b.sh \"$REPO_ROOT\"/c.toml $REPO_ROOT/../x $REPO_ROOT/",
        );
        assert_eq!(got, ["scripts", "a/b.sh", "c.toml"]);
        let r = Repo::new();
        let named: Vec<String> = named_paths(&r.root).unwrap().into_iter().collect();
        assert_eq!(named, ["scripts/x.sh", "tools"]);
    }

    #[test]
    fn the_artifact_line_names_the_bin_cargo_built() {
        let out = r#"{"reason":"compiler-artifact","target":{"name":"conductor_core","kind":["lib"]},"executable":null}
{"reason":"compiler-message","message":{}}
{"reason":"compiler-artifact","target":{"name":"conductor","kind":["bin"]},"executable":"/t/debug/conductor"}
{"reason":"build-finished","success":true}"#;
        assert_eq!(
            artifact_executable(out, "conductor"),
            Some(PathBuf::from("/t/debug/conductor"))
        );
        assert_eq!(artifact_executable(out, "other"), None);
        let args: Vec<String> = ["-p", "x", "--bin", "conductor"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(bin_name(&args), Some("conductor"));
        assert_eq!(bin_name(&["--bin=c".to_string()]), Some("c"));
    }

    fn write_record(store: &Store, sha: &str, memo: Option<Value>) {
        let result = Recorder::default().result(
            None,
            &Common::default(),
            "test",
            vec![StageStatus {
                stage: Stage::Test,
                status: "fail".to_string(),
                seconds: 0,
                note: None,
                passed_on: None,
            }],
        );
        store
            .write_with(sha, Stage::Test, &result, true, None, memo)
            .unwrap();
        // records() sorts by recorded_at, which has sub-second precision.
        std::thread::sleep(std::time::Duration::from_millis(5));
    }

    fn memo(passed_on: &str, key: &str) -> ScriptTestsMemo {
        ScriptTestsMemo {
            passed_on: passed_on.to_string(),
            key: key.to_string(),
            summary: format!("passed: 1, failed: 0 ({passed_on})"),
        }
    }

    #[test]
    fn find_takes_the_newest_memo_with_the_key_and_skips_a_garbled_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().to_path_buf());
        write_record(&store, "c1", to_value(&memo("c1", "k")));
        write_record(&store, "c2", to_value(&memo("c2", "k")));
        write_record(&store, "c3", to_value(&memo("c3", "other")));
        write_record(&store, "c4", None);
        let mut warnings = Vec::new();
        assert_eq!(
            find(&store, "k", |w| warnings.push(w.to_string())),
            Some(memo("c2", "k"))
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(find(&store, "none", |_| {}), None);
        // A garbled memo, newest, is skipped with a warning; the older one still counts.
        write_record(&store, "c5", Some(serde_json::json!("x")));
        assert_eq!(
            find(&store, "k", |w| warnings.push(w.to_string())),
            Some(memo("c2", "k"))
        );
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("can't be read"), "{warnings:?}");
    }

    #[test]
    fn a_record_without_the_field_still_reads() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().to_path_buf());
        write_record(&store, "c1", None);
        let text = std::fs::read_to_string(dir.path().join("c1/test.json")).unwrap();
        assert!(!text.contains("script_tests"), "{text}");
        let rec = store.read("c1", Stage::Test).unwrap().unwrap();
        assert!(rec.script_tests.is_none());
    }

    #[test]
    fn the_reuse_prefix_names_the_commit() {
        assert_eq!(
            reuse_prefix("0123456789abcdef"),
            "passed at 0123456789ab, what the tests read unchanged; "
        );
    }
}
