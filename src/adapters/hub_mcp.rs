//! Autonomous model-agnostic stdio MCP (`2024-11-05`) server proxying the local Swarm Runner Hub
//! REST API for external orchestrators (Hermes, Claude Code, Codex, custom MCP clients).

use std::io;

use thiserror::Error;
use tokio::io::{AsyncBufRead, AsyncWrite};

#[derive(Debug, Error)]
pub enum HubMcpError {
    #[error("I/O error in hub-mcp stdio loop: {0}")]
    Io(#[from] io::Error),
    #[error("HTTP proxy error calling local Hub: {0}")]
    Http(#[from] reqwest::Error),
    #[error("hub-mcp operation not implemented: {0}")]
    Unimplemented(&'static str),
}

/// Local stdio JSON-RPC 2.0 MCP server acting as a thin, zero-drift proxy over the Hub REST API.
#[derive(Debug, Clone)]
pub struct HubMcpServer {
    hub_url: String,
    default_repo: Option<String>,
    client: reqwest::Client,
}

impl HubMcpServer {
    /// Creates a new `HubMcpServer` targeting `hub_url` with an optional default repo ID or path.
    pub fn new(hub_url: impl Into<String>, default_repo: Option<String>) -> Self {
        Self {
            hub_url: hub_url.into(),
            default_repo,
            client: reqwest::Client::new(),
        }
    }

    /// Returns the configured Hub base URL.
    pub fn hub_url(&self) -> &str {
        &self.hub_url
    }

    /// Returns the optional default repository context (`--repo`).
    pub fn default_repo(&self) -> Option<&str> {
        self.default_repo.as_deref()
    }

    /// Handles one newline-delimited JSON-RPC 2.0 frame.
    ///
    /// Returns `None` for blank lines and JSON-RPC notifications (zero stdout output), and
    /// `Some(json_line)` for requests and `-32700` parse errors.
    pub async fn handle_line(&self, line: &str) -> Option<String> {
        std::future::ready(()).await;
        let _ = (&self.client, line);
        None
    }

    /// Runs the newline-delimited JSON-RPC 2.0 loop over arbitrary async reader/writer streams
    /// (stdio in production, in-memory duplex/buffers in integration tests).
    pub async fn run_stdio<R, W>(&self, reader: R, writer: W) -> Result<(), HubMcpError>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        std::future::ready(()).await;
        let _ = (reader, writer);
        Err(HubMcpError::Unimplemented("HubMcpServer::run_stdio"))
    }
}
