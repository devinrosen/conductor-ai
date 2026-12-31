//! gen-pipeline-types: write `pipeline/pr-facts.schema.json`,
//! `pipeline/pr-ready-decision.schema.json` and `.conductor/scripts/pr_ready_types.py`, the types of
//! the merge check's facts and decision, from the Rust types
//! (`conductor_core::pipeline::pipeline_types`).
//!
//! Usage: `cargo run --bin gen-pipeline-types`

use conductor_core::pipeline::pipeline_types::generated_files;

fn main() -> std::io::Result<()> {
    for (path, content) in generated_files() {
        std::fs::write(&path, content)?;
        println!("wrote {}", path.display());
    }
    Ok(())
}
