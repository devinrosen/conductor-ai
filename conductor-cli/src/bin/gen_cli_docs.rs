//! gen-cli-docs: write `docs/cli/` from the clap definitions: an index plus one page per
//! top-level command with the `--help` text of every subcommand (#3974).
//!
//! Usage: `cargo run --bin gen-cli-docs`

// conductor-cli has no library target, so this binary compiles the files that define the
// clap tree itself. Most of what they hold is used only by the `conductor` binary.
#[allow(dead_code)]
#[path = "../cli_docs.rs"]
mod cli_docs;
#[allow(dead_code)]
#[path = "../color.rs"]
mod color;
#[allow(dead_code)]
#[path = "../commands.rs"]
mod commands;

fn main() -> std::io::Result<()> {
    let files = cli_docs::generated_files();
    let dir = cli_docs::docs_dir();
    std::fs::create_dir_all(&dir)?;
    // A page whose command is gone must not stay behind.
    for entry in std::fs::read_dir(&dir)? {
        let path = entry?.path();
        let is_md = path.extension().is_some_and(|ext| ext == "md");
        if is_md && !files.iter().any(|(p, _)| p.file_name() == path.file_name()) {
            std::fs::remove_file(&path)?;
            println!("removed {}", path.display());
        }
    }
    for (path, content) in files {
        std::fs::write(&path, content)?;
        println!("wrote {}", path.display());
    }
    Ok(())
}
