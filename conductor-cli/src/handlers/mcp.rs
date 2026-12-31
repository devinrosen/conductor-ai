use anyhow::{Context, Result};

use crate::commands::McpCommands;

pub fn handle_mcp(command: McpCommands) -> Result<()> {
    match command {
        McpCommands::Serve => {
            // Before the runtime starts any thread: it removes a variable from the environment.
            let resumed = crate::mcp::take_handoff();
            let rt = tokio::runtime::Runtime::new()
                .context("failed to create tokio runtime for MCP server")?;
            rt.block_on(crate::mcp::serve(resumed))?;
        }
        // Dispatched in `main` before the database opens; kept here for completeness.
        McpCommands::HandoffCheck => crate::mcp::print_handoff_format(),
    }
    Ok(())
}
