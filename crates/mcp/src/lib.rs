//! The built-in MCP server (ADR-0006): agents list, search and read mail from the local store and
//! save drafts, with email content fenced as untrusted and every call logged.

mod fence;
mod run;
mod server;

use rmcp::ServiceExt;

pub use run::run_default;
pub use server::{Connect, MailServer};

/// Serves `server` over stdin and stdout (`rust-mail mcp`) until the client disconnects.
pub async fn serve_stdio<C: Connect>(server: MailServer<C>) -> std::io::Result<()> {
    let running = server
        .serve(rmcp::transport::stdio())
        .await
        .map_err(std::io::Error::other)?;
    running.waiting().await.map_err(std::io::Error::other)?;
    Ok(())
}
