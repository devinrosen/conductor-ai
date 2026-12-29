//! gen-config-schemas: write `docs/schemas/{pipeline,verify,config}.json`, the JSON Schemas of
//! `.conductor/pipeline.toml`, `.conductor/verify.toml` and `~/.conductor/config.toml`, from the
//! types that read them (`conductor_core::settings_schema`).
//!
//! Usage: `cargo run --bin gen-config-schemas`

use conductor_core::settings_schema::generated_files;

fn main() -> std::io::Result<()> {
    for (path, content) in generated_files() {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, content)?;
        println!("wrote {}", path.display());
    }
    Ok(())
}
