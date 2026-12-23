//! The CLI reference kept in git: `docs/cli/`, an index plus one page per top-level command
//! with the `--help` text of it and every subcommand under it, rendered from the clap
//! definitions in [`Cli`] (#3974). The `gen-cli-docs` binary writes the pages, and a test here
//! fails when a committed copy is out of date.

use std::fmt::Write;
use std::path::{Path, PathBuf};

use clap::{Command, CommandFactory};

use crate::commands::Cli;

/// The command that writes `docs/cli/`.
pub const REGENERATE: &str = "cargo run --bin gen-cli-docs";

/// The width the help text is wrapped at, whatever the terminal.
const WIDTH: usize = 100;

/// The directory the pages are written to.
pub fn docs_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/cli")
}

/// The committed files, as `(path, content)`: `README.md` first, then one page per visible
/// top-level command in declaration order.
pub fn generated_files() -> Vec<(PathBuf, String)> {
    let root = root_command();
    let dir = docs_dir();
    let mut files = vec![(dir.join("README.md"), render_index(&root))];
    for cmd in visible_subcommands(&root) {
        files.push((
            dir.join(format!("{}.md", cmd.get_name())),
            render_page(&root, cmd),
        ));
    }
    files
}

/// The `.md` files in `dir` that no entry of `files` generates, sorted: pages whose command is
/// gone.
pub fn stale_pages(dir: &Path, files: &[(PathBuf, String)]) -> std::io::Result<Vec<PathBuf>> {
    let mut stale = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let is_md = path.extension().is_some_and(|ext| ext == "md");
        if is_md && !files.iter().any(|(p, _)| p.file_name() == path.file_name()) {
            stale.push(path);
        }
    }
    stale.sort();
    Ok(stale)
}

/// The clap tree, built so that every subcommand's usage line names its full path.
fn root_command() -> Command {
    // `term_width` and `max_term_width` keep the wrapping fixed, so the pages don't depend on
    // the terminal of whoever generates them.
    let mut root = Cli::command().term_width(WIDTH).max_term_width(WIDTH);
    root.build();
    root
}

/// The subcommands a user sees: not hidden, and not clap's generated `help`.
fn visible_subcommands(cmd: &Command) -> impl Iterator<Item = &Command> {
    cmd.get_subcommands()
        .filter(|sub| !sub.is_hide_set() && sub.get_name() != "help")
}

/// The long help (`--help`) of `cmd`, without styling or trailing whitespace.
fn help_text(cmd: &Command) -> String {
    let text = cmd.clone().render_long_help().to_string();
    let mut out = String::new();
    for line in text.trim_end().lines() {
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// `text` in a fenced `text` block, with a fence longer than any run of backticks in it.
fn fenced(out: &mut String, text: &str) {
    let mut longest = 0;
    let mut run = 0;
    for c in text.chars() {
        if c == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    let fence = "`".repeat(longest.max(2) + 1);
    write!(out, "{fence}text\n{text}{fence}\n").expect("writing to a String");
}

fn marker() -> String {
    format!("<!-- Generated from the clap definitions: don't edit. Run `{REGENERATE}` instead. -->")
}

/// The first line of a command's about text, for the index table.
fn summary(cmd: &Command) -> String {
    cmd.get_about()
        .map(|about| about.to_string())
        .unwrap_or_default()
        .lines()
        .next()
        .unwrap_or_default()
        .replace('|', "\\|")
}

fn aliases(cmd: &Command) -> Vec<&str> {
    cmd.get_visible_aliases().collect()
}

/// `docs/cli/README.md`: the root help and a table of the top-level commands.
fn render_index(root: &Command) -> String {
    let name = root.get_name();
    let mut out = format!(
        "# {name} CLI reference\n\
         \n\
         {marker}\n\
         \n\
         Every command, argument and option of `{name}`, as its `--help` prints them. \
         The pages are generated from the clap definitions with `{REGENERATE}`.\n\
         \n",
        marker = marker(),
    );
    fenced(&mut out, &help_text(root));
    out.push_str("\n| Command | Aliases | Description |\n| --- | --- | --- |\n");
    for cmd in visible_subcommands(root) {
        let sub = cmd.get_name();
        let aliases = aliases(cmd)
            .iter()
            .map(|alias| format!("`{alias}`"))
            .collect::<Vec<_>>()
            .join(", ");
        writeln!(
            out,
            "| [`{name} {sub}`]({sub}.md) | {aliases} | {} |",
            summary(cmd)
        )
        .expect("writing to a String");
    }
    out
}

/// The page of one top-level command: its own help, then each subcommand's, depth first.
fn render_page(root: &Command, cmd: &Command) -> String {
    let path = format!("{} {}", root.get_name(), cmd.get_name());
    let mut out = format!("# {path}\n\n{}\n\n", marker());
    write_aliases(&mut out, cmd);
    fenced(&mut out, &help_text(cmd));
    render_subcommands(&mut out, cmd, &path);
    out
}

fn write_aliases(out: &mut String, cmd: &Command) {
    let aliases = aliases(cmd);
    if !aliases.is_empty() {
        let list = aliases
            .iter()
            .map(|alias| format!("`{alias}`"))
            .collect::<Vec<_>>()
            .join(", ");
        writeln!(out, "Aliases: {list}\n").expect("writing to a String");
    }
}

fn render_subcommands(out: &mut String, cmd: &Command, path: &str) {
    for sub in visible_subcommands(cmd) {
        let sub_path = format!("{path} {}", sub.get_name());
        write!(out, "\n## {sub_path}\n\n").expect("writing to a String");
        write_aliases(out, sub);
        fenced(out, &help_text(sub));
        render_subcommands(out, sub, &sub_path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn committed_files_are_current() {
        let files = generated_files();
        let mut problems = Vec::new();
        for (path, expected) in &files {
            match std::fs::read_to_string(path) {
                Ok(committed) if committed == *expected => {}
                Ok(_) => problems.push(format!("{} differs", path.display())),
                Err(_) => problems.push(format!("{} is missing", path.display())),
            }
        }
        // A missing directory is already reported above, file by file.
        for path in stale_pages(&docs_dir(), &files).unwrap_or_default() {
            problems.push(format!("{} is no longer generated", path.display()));
        }
        assert!(
            problems.is_empty(),
            "docs/cli/ is out of date: run `{REGENERATE}` and commit docs/cli/.\n{}",
            problems.join("\n")
        );
    }

    #[test]
    fn stale_pages_lists_only_ungenerated_markdown() {
        let dir = tempfile::tempdir().expect("temp dir");
        for name in ["README.md", "gone.md", "notes.txt"] {
            std::fs::write(dir.path().join(name), "").expect("write");
        }
        // Matching is by file name, whatever directory the generated path names.
        let files = [(PathBuf::from("elsewhere/README.md"), String::new())];
        let stale = stale_pages(dir.path(), &files).expect("read dir");
        assert_eq!(stale, [dir.path().join("gone.md")]);
    }

    /// `X.Y.Z` as numbers; `None` for anything else.
    fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
        let mut parts = text.split('.').map(|part| part.parse::<u64>().ok());
        let version = (parts.next()??, parts.next()??, parts.next()??);
        parts.next().is_none().then_some(version)
    }

    /// The versions in `text` that have `current`'s major version and are greater than it.
    fn later_versions<'a>(text: &'a str, current: &str) -> Vec<&'a str> {
        let current = parse_version(current).expect("the current version is X.Y.Z");
        let is_later = |v: (u64, u64, u64)| v.0 == current.0 && v > current;
        text.split(|c: char| !c.is_ascii_digit() && c != '.')
            .map(|token| token.trim_matches('.'))
            .filter(|token| parse_version(token).is_some_and(is_later))
            .collect()
    }

    #[test]
    fn later_versions_finds_only_later_ones_of_the_same_major() {
        let later = |text| later_versions(text, "0.41.2");
        assert_eq!(later("the 0.42.0 milestone"), ["0.42.0"]);
        assert_eq!(later("v0.41.3, `0.100.0`."), ["0.41.3", "0.100.0"]);
        // The current version is version_is_not_in_the_files' to refuse.
        assert!(later("0.41.2, 0.41.1 and 0.9.9").is_empty());
        assert!(later("a neutral 1.2.0").is_empty());
        assert!(later("0.42, 0.0.0.0, 127.0.0.1, 0..42.0 and ...").is_empty());
    }

    /// Tests that depend on the release's version: the release runs them after the version bump
    /// (docs/development.md, "Tests that depend on the version").
    mod release_version {
        use super::*;

        #[test]
        fn version_is_not_in_the_files() {
            let version = env!("CARGO_PKG_VERSION");
            for (path, content) in generated_files() {
                assert!(
                    !content.contains(version),
                    "{} contains the version {version}",
                    path.display()
                );
            }
        }

        /// A later version is refused too, so an example naming a coming release fails in the PR
        /// that writes it rather than at that release (#4322).
        #[test]
        fn later_versions_are_not_in_the_files() {
            let version = env!("CARGO_PKG_VERSION");
            for (path, content) in generated_files() {
                let later = later_versions(&content, version);
                assert!(
                    later.is_empty(),
                    "{} contains {}, later than the version {version}: a release with that number \
                     would fail. Use a neutral example such as 1.2.0 in the help text.",
                    path.display(),
                    later.join(", ")
                );
            }
        }
    }

    fn collect_paths(cmd: &Command, path: &str, out: &mut Vec<String>) {
        for sub in visible_subcommands(cmd) {
            let sub_path = format!("{path} {}", sub.get_name());
            out.push(sub_path.clone());
            collect_paths(sub, &sub_path, out);
        }
    }

    #[test]
    fn every_subcommand_is_covered() {
        let root = root_command();
        let files = generated_files();
        let all: String = files.iter().map(|(_, content)| content.as_str()).collect();
        for top in visible_subcommands(&root) {
            let top_path = format!("conductor {}", top.get_name());
            assert!(
                all.contains(&format!("# {top_path}\n")),
                "no page for {top_path}"
            );
            let mut paths = Vec::new();
            collect_paths(top, &top_path, &mut paths);
            for path in paths {
                assert!(
                    all.contains(&format!("\n## {path}\n")),
                    "no section for {path}"
                );
            }
        }
        // One page per top-level command, plus the index.
        assert_eq!(files.len(), visible_subcommands(&root).count() + 1);
        assert!(all.contains("\n## conductor workflow run\n"));
    }

    #[test]
    fn hidden_commands_are_left_out() {
        let all: String = generated_files()
            .iter()
            .map(|(_, content)| content.clone())
            .collect();
        assert!(!all.contains("## conductor workflow launch-detached\n"));
        assert!(!all.contains("## conductor session hook\n"));
        assert!(!all.contains("## conductor workflow help\n"));
        assert!(!all.contains("launch-detached"));
    }
}
