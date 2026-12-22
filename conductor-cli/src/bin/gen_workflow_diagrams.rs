//! gen-workflow-diagrams: rewrite the generated workflow diagrams in `pipeline/README.md`
//! (ticket-to-pr and review-pr, from `.conductor/workflows/`) with
//! `conductor_core::workflow::diagram` (#4283). conductor-core's
//! `committed_readme_diagrams_are_current` test fails when they are stale.
//!
//! Usage: `cargo run --bin gen-workflow-diagrams`

use std::path::Path;

use anyhow::Context;

fn main() -> anyhow::Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let path = root.join("pipeline/README.md");
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let updated = conductor_core::workflow::diagram::readme_with_diagrams(&text, &root)?;
    if updated == text {
        println!("{} is current", path.display());
    } else {
        std::fs::write(&path, updated).with_context(|| format!("writing {}", path.display()))?;
        println!("wrote {}", path.display());
    }
    Ok(())
}
