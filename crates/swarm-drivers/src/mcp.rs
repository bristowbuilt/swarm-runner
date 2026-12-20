//! MCP server passthrough: a turn names a Claude-style `{"mcpServers": {...}}` JSON file in
//! `TurnRequest.env[SWARM_MCP_CONFIG]`. Claude (`--mcp-config`), Codex (`-c mcp_servers.*`)
//! and ACP (`mcpServers`) hand those servers to their agent, blind turns included. Pi RPC does
//! **not** pass `SWARM_MCP_CONFIG` as an MCP flag (the variable is only in its environment), and
//! Pi 1.8+'s built-in MCP client is disabled on blinded turns via `--no-mcp`.

use std::collections::BTreeMap;

use serde::Deserialize;
use swarm_core::ports::TurnRequest;

use crate::error::DriverError;

/// `TurnRequest.env` key holding the path of the MCP config file for the turn.
pub const MCP_CONFIG_ENV: &str = "SWARM_MCP_CONFIG";

/// One stdio MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct McpServer {
    #[serde(skip)]
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct McpConfigFile {
    #[serde(rename = "mcpServers", default)]
    mcp_servers: BTreeMap<String, McpServer>,
}

/// The MCP config path for this turn, if any.
pub fn mcp_config_path(req: &TurnRequest) -> Option<&str> {
    req.env
        .get(MCP_CONFIG_ENV)
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
}

/// Parses a `{"mcpServers": {"name": {"command", "args", "env"}}}` document, sorted by name.
pub fn parse_mcp_config(raw: &str) -> Result<Vec<McpServer>, DriverError> {
    let file: McpConfigFile = serde_json::from_str(raw)
        .map_err(|err| DriverError::SpawnFailed(format!("invalid MCP config: {err}")))?;
    Ok(file
        .mcp_servers
        .into_iter()
        .map(|(name, server)| McpServer { name, ..server })
        .collect())
}

/// The servers configured for `req`; empty when no MCP config is set.
pub fn load_mcp_servers(req: &TurnRequest) -> Result<Vec<McpServer>, DriverError> {
    let Some(path) = mcp_config_path(req) else {
        return Ok(Vec::new());
    };
    let raw = std::fs::read_to_string(path)
        .map_err(|err| DriverError::SpawnFailed(format!("cannot read MCP config {path}: {err}")))?;
    parse_mcp_config(&raw)
}
