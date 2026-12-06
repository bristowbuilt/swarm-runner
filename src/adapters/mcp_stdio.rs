use std::io::{self, BufRead, Write};

use serde_json::{Value, json};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum McpStdioError {
    #[error("I/O error on stdio bridge: {0}")]
    Io(#[from] io::Error),
    #[error("HTTP error forwarding to local MCP board: {0}")]
    Http(#[from] reqwest::Error),
}

/// Bridges standard newline-delimited JSON-RPC 2.0 MCP stdio to our local `axum` `/mcp` endpoint
/// authenticated with the worker's scoped bearer token.
pub async fn run_mcp_stdio_bridge(url: &str, token: &str) -> Result<(), McpStdioError> {
    let client = reqwest::Client::new();
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();

    for line_res in stdin.lock().lines() {
        let line = line_res?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(payload) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        // JSON-RPC notifications (no `id` field, e.g. `notifications/initialized`) expect no reply.
        let has_id = payload.get("id").is_some_and(|v| !v.is_null());
        if !has_id {
            continue;
        }

        let id = payload.get("id").cloned().unwrap_or(Value::Null);
        let reply = match client
            .post(url)
            .bearer_auth(token)
            .json(&payload)
            .send()
            .await
        {
            Ok(resp) => match resp.json::<Value>().await {
                Ok(body) => body,
                Err(err) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32603, "message": format!("invalid MCP response: {err}") }
                }),
            },
            Err(err) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32603, "message": format!("board HTTP bridge error: {err}") }
            }),
        };

        if let Ok(encoded) = serde_json::to_string(&reply) {
            writeln!(stdout, "{encoded}")?;
            stdout.flush()?;
        }
    }

    Ok(())
}
