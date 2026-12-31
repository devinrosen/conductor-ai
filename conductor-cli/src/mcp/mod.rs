//! `conductor mcp serve` — stdio MCP server exposing conductor resources and tools.
//!
//! All DB access runs inside `tokio::task::spawn_blocking` since `rusqlite::Connection`
//! is `!Send`. On unix the stdio transport is conductor's own (`swap`), so that the server
//! can go on as a newly installed build without a reconnect (#4699); elsewhere it is rmcp's.

#[macro_use]
mod helpers;

mod resources;
mod server;
#[cfg(unix)]
mod stdio;
mod subscriptions;
#[cfg(unix)]
mod swap;
mod tools;

use anyhow::Context as _;

pub use server::ConductorMcpServer;

/// The handoff format a server writes when it switches to a newly installed build, and that
/// `conductor mcp handoff-check` names. A contract between builds: change it only together with
/// a new format the reader accepts.
pub const HANDOFF_FORMAT: u32 = 1;

/// What `conductor mcp handoff-check` prints: the handoff formats this build resumes from.
pub fn print_handoff_format() {
    println!("{HANDOFF_FORMAT}");
}

/// What a former build of this server handed over, when this process is one it switched to.
#[cfg(unix)]
pub use swap::Resumed;
#[cfg(not(unix))]
pub type Resumed = std::convert::Infallible;

/// The handoff of a former build, read and removed from the environment. Call it before any
/// thread starts.
#[cfg(unix)]
pub use swap::take_handoff;
#[cfg(not(unix))]
pub fn take_handoff() -> Option<Resumed> {
    None
}

/// Start the stdio MCP server and block until the client disconnects. `resumed` is what a
/// former build handed over, when there was one.
pub async fn serve(resumed: Option<Resumed>) -> anyhow::Result<()> {
    // Registered here, not in `ConductorMcpServer::new()`, so unit tests don't register. After a
    // switch it is the same PID, so the record of the former build is replaced.
    let _process_guard = conductor_core::process_registry::register_or_warn(
        conductor_core::process_registry::ProcessKind::Mcp,
    );
    crate::background::launch::pin_run_exe();
    let server = ConductorMcpServer::new();
    // On unix, keep the JSON-RPC pipes off fd 0/1 so spawned children can't
    // read requests or write into responses (#3093). See `stdio`.
    #[cfg(unix)]
    {
        let (reader, writer) =
            stdio::isolate_stdio().context("failed to isolate MCP stdio from child processes")?;
        swap::serve(server, reader, writer, resumed).await
    }
    #[cfg(not(unix))]
    {
        let _ = resumed;
        let service = rmcp::serve_server(server, rmcp::transport::stdio()).await?;
        service.waiting().await?;
        Ok(())
    }
}
