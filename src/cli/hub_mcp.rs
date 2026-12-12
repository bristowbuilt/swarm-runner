//! CLI entrypoint for `swarm-runner hub-mcp [--hub-url <url>] [--repo <path-or-id>]`.

use std::process::ExitCode;

use crate::adapters::hub_mcp::HubMcpServer;
use crate::core::hub_mcp::resolve_hub_mcp_url;

/// Runs the autonomous local Hub stdio MCP server, writing diagnostics strictly to `stderr`.
pub async fn run_hub_mcp_cli(hub_url: Option<String>, default_repo: Option<String>) -> ExitCode {
    let env_url = std::env::var("SWARM_HUB_URL").ok();
    let resolved_url = resolve_hub_mcp_url(hub_url.as_deref(), env_url.as_deref());
    let server = HubMcpServer::new(resolved_url, default_repo);
    let stdin = tokio::io::BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    match server.run_stdio(stdin, stdout).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("hub-mcp error: {err}");
            ExitCode::from(1)
        }
    }
}
