//! The `#:schema` first line of `.conductor/pipeline.toml` and `.conductor/verify.toml` (#4425),
//! which tells the TOML language server Taplo, and the editor extensions built on it, where the
//! file's JSON Schema is:
//!
//! ```toml
//! #:schema https://raw.githubusercontent.com/devinrosen/conductor-ai/v0.49.0/docs/schemas/pipeline.json
//! ```
//!
//! `conductor pipeline bump` moves the version in it ([`rewrite_schema_line`]) and never adds
//! one: a repo chooses to have the line.

use super::pin::validate_version;
use super::{BASE_OWNER, BASE_REPO};

/// The schemas a `#:schema` line may name, `docs/schemas/<name>.json`.
const SCHEMA_NAMES: [&str; 3] = ["pipeline", "verify", "config"];

/// `text` with the version in its first line set to `version`, when that line is a `#:schema`
/// line naming one of conductor-ai's schemas at a release tag,
/// `#:schema https://raw.githubusercontent.com/<owner>/<repo>/vX.Y.Z/docs/schemas/<name>.json`.
/// `None` when the file has no such line (a relative path, another host or a branch are left
/// alone) or it names `version` already. The rest of the file is kept byte for byte.
pub fn rewrite_schema_line(text: &str, version: &str) -> Option<String> {
    let line_end = text.find('\n').unwrap_or(text.len());
    let line = &text[..line_end];
    let content = line.trim_end_matches('\r').trim_end();
    let url = content.trim_start().strip_prefix("#:schema")?;
    let url_start = content.len() - url.trim_start().len();
    let url = url.trim_start();
    let prefix = format!("https://raw.githubusercontent.com/{BASE_OWNER}/{BASE_REPO}/v");
    let rest = url.strip_prefix(&prefix)?;
    let (old, path) = rest.split_once('/')?;
    validate_version(old).ok()?;
    let name = path
        .strip_prefix("docs/schemas/")?
        .strip_suffix(".json")?;
    if !SCHEMA_NAMES.contains(&name) || old == version {
        return None;
    }
    let version_start = url_start + prefix.len();
    let version_end = version_start + old.len();
    let mut out = String::with_capacity(text.len() + version.len());
    out.push_str(&text[..version_start]);
    out.push_str(version);
    out.push_str(&text[version_end..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINE: &str = "#:schema https://raw.githubusercontent.com/devinrosen/conductor-ai/v0.48.0/docs/schemas/pipeline.json";

    #[test]
    fn moves_the_version_and_keeps_the_rest() {
        let text = format!("{LINE}\n# pin\nbase = \"0.48.0\"\n");
        let got = rewrite_schema_line(&text, "0.49.0").unwrap();
        assert_eq!(
            got,
            "#:schema https://raw.githubusercontent.com/devinrosen/conductor-ai/v0.49.0/docs/schemas/pipeline.json\n# pin\nbase = \"0.48.0\"\n"
        );
    }

    #[test]
    fn keeps_crlf_and_spaces_around_the_line() {
        let text = format!("  {LINE}  \r\nbase = \"0.48.0\"\r\n");
        let got = rewrite_schema_line(&text, "0.49.10").unwrap();
        assert_eq!(got, text.replace("/v0.48.0/", "/v0.49.10/"));
    }

    #[test]
    fn a_file_that_is_only_the_line_moves_too() {
        let verify = LINE.replace("pipeline.json", "verify.json");
        assert_eq!(
            rewrite_schema_line(&verify, "0.50.0").unwrap(),
            verify.replace("v0.48.0", "v0.50.0")
        );
    }

    #[test]
    fn leaves_other_lines_and_files_without_the_line_alone() {
        for text in [
            "base = \"0.48.0\"\n".to_string(),
            String::new(),
            // Not the first line.
            format!("# pin\n{LINE}\n"),
            // A path in the repo.
            "#:schema ../docs/schemas/pipeline.json\n".to_string(),
            // Another host, another repo, a branch, no `v`, an unknown schema.
            LINE.replace("raw.githubusercontent.com", "example.com"),
            LINE.replace("conductor-ai/", "fork/"),
            LINE.replace("v0.48.0", "main"),
            LINE.replace("v0.48.0", "0.48.0"),
            LINE.replace("pipeline.json", "quality-config.json"),
            // A plain comment.
            format!("# {LINE}\n"),
        ] {
            assert_eq!(rewrite_schema_line(&text, "0.49.0"), None, "{text}");
        }
    }

    #[test]
    fn a_line_at_the_version_already_is_left_alone() {
        assert_eq!(rewrite_schema_line(LINE, "0.48.0"), None);
    }
}
