//! gen-api-docs: write `docs/api/openapi.json` and `docs/api/routes.md` from the route code.
//!
//! Usage: `cargo run --bin gen-api-docs`

use conductor_server::api_docs::generated_files;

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
