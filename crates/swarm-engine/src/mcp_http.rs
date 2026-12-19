//! Minimal HTTP/1.1 plumbing for the per-run MCP endpoint: request parsing, responses, a
//! one-shot JSON POST client, and the stdio <-> HTTP bridge agent CLIs launch as their MCP
//! server (`SWARM_MCP_URL` / `SWARM_MCP_TOKEN`).

use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt,
};
use tokio::net::TcpStream;

use crate::error::EngineError;

/// Env var naming the run's MCP endpoint for the bridge.
pub(crate) const MCP_URL_ENV: &str = "SWARM_MCP_URL";
/// Env var holding the member's bearer token for the bridge.
pub(crate) const MCP_TOKEN_ENV: &str = "SWARM_MCP_TOKEN";

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

/// One parsed request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HttpRequest {
    pub method: String,
    pub path: String,
    pub bearer: Option<String>,
    pub body: Vec<u8>,
}

fn bad(msg: impl Into<String>) -> EngineError {
    EngineError::InvalidInput(msg.into())
}

/// Reads one request (headers capped at 64 KiB, body at 4 MiB).
pub(crate) async fn read_request<R: AsyncRead + Unpin>(
    stream: &mut R,
) -> Result<HttpRequest, EngineError> {
    let (head, mut body) = read_head(stream).await?;
    let mut lines = head.split("\r\n");
    let mut start = lines.next().unwrap_or_default().split_whitespace();
    let method = start.next().unwrap_or_default().to_owned();
    let path = start.next().unwrap_or_default().to_owned();
    let (mut length, mut bearer) = (0usize, None);
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            length = value
                .parse()
                .map_err(|e| bad(format!("bad content-length: {e}")))?;
        } else if name.eq_ignore_ascii_case("authorization") {
            bearer = value
                .strip_prefix("Bearer ")
                .map(|t| t.trim().to_owned())
                .filter(|t| !t.is_empty());
        }
    }
    if length > MAX_BODY_BYTES {
        return Err(bad("request body too large"));
    }
    if body.len() < length {
        let mut rest = vec![0u8; length - body.len()];
        stream.read_exact(&mut rest).await?;
        body.extend_from_slice(&rest);
    }
    body.truncate(length);
    Ok(HttpRequest {
        method,
        path,
        bearer,
        body,
    })
}

/// Reads up to the blank line; returns the header text and any body bytes already read.
async fn read_head<R: AsyncRead + Unpin>(stream: &mut R) -> Result<(String, Vec<u8>), EngineError> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = buf.split_off(pos + 4);
            buf.truncate(pos);
            return Ok((String::from_utf8_lossy(&buf).into_owned(), rest));
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err(bad("request headers too large"));
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Err(bad("connection closed before headers ended"));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// Writes a complete `Connection: close` response.
pub(crate) async fn write_response<W: AsyncWrite + Unpin>(
    stream: &mut W,
    status: u16,
    body: &str,
) -> Result<(), EngineError> {
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        401 => "Unauthorized",
        404 => "Not Found",
        _ => "Bad Request",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
         connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body.as_bytes()).await?;
    stream.flush().await?;
    Ok(())
}

/// POSTs `body` to `url` (`http://host:port/path`) with a bearer token; returns
/// `(status, body)`.
pub(crate) async fn post_json(
    url: &str,
    token: &str,
    body: &str,
) -> Result<(u16, String), EngineError> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| bad(format!("unsupported MCP url {url:?}")))?;
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let mut stream = TcpStream::connect(authority).await?;
    let request = format!(
        "POST /{path} HTTP/1.1\r\nhost: {authority}\r\nauthorization: Bearer {token}\r\n\
         content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    let text = String::from_utf8_lossy(&raw);
    let (head, payload) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| bad("malformed HTTP response"))?;
    Ok((status, payload.to_owned()))
}

/// Relays newline-delimited JSON-RPC from `input` to the MCP endpoint and writes each
/// non-empty reply as one line to `output` (stdio transport for agent CLIs). An HTTP error
/// on a request (one with an `id`) becomes a JSON-RPC error, so the client never waits for
/// a reply that is not coming.
pub(crate) async fn bridge_stdio<R, W>(
    input: R,
    mut output: W,
    url: &str,
    token: &str,
) -> Result<(), EngineError>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut lines = input.lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let (status, reply) = post_json(url, token, &line).await?;
        let id = serde_json::from_str::<serde_json::Value>(&line)
            .ok()
            .and_then(|v| v.get("id").cloned());
        let refused = match id {
            Some(id) if status >= 400 => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32001, "message": format!("MCP endpoint refused the request (HTTP {status})")},
            })
            .to_string(),
            _ => reply,
        };
        let reply = refused.trim();
        if !reply.is_empty() {
            output.write_all(reply.as_bytes()).await?;
            output.write_all(b"\n").await?;
            output.flush().await?;
        }
    }
    Ok(())
}

/// [`bridge_stdio`] on this process's stdin/stdout with the endpoint from the environment;
/// the entry point a `mcp-bridge` subcommand calls.
pub async fn run_stdio_bridge_from_env() -> Result<(), EngineError> {
    let var = |k: &str| std::env::var(k).map_err(|e| bad(format!("{k}: {e}")));
    let (url, token) = (var(MCP_URL_ENV)?, var(MCP_TOKEN_ENV)?);
    let stdin = tokio::io::BufReader::new(tokio::io::stdin());
    bridge_stdio(stdin, tokio::io::stdout(), &url, &token).await
}
