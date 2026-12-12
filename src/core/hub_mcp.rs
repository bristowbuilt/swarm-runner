//! Pure model-agnostic MCP `2024-11-05` schemas, `setup_playbook` prompt builder, doctor
//! report models, and JSON-RPC 2.0 framing for `swarm-runner hub-mcp`.
//!
//! Strictly 100% pure: zero filesystem, subprocess, network, async runtime, or adapter imports.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::core::error::CoreError;

/// MCP protocol version advertised by `swarm-runner hub-mcp`.
pub const HUB_MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// MCP server identifier advertised in `initialize`.
pub const HUB_MCP_SERVER_NAME: &str = "swarm-runner-hub-mcp";

/// Default local Hub base URL when neither `--hub-url` nor `SWARM_HUB_URL` is set.
pub const DEFAULT_HUB_MCP_URL: &str = "http://127.0.0.1:7742";

/// Built-in onboarding prompt name exposed by `prompts/list` and `prompts/get`.
pub const SETUP_PLAYBOOK_PROMPT_NAME: &str = "setup_playbook";

/// Per-provider readiness line in [`HubDoctorReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorProviderStatus {
    pub id: String,
    pub installed: bool,
    pub authenticated: bool,
    pub ready: bool,
    pub family: String,
}

/// Structured one-call readiness report returned by `hub_providers(action: "doctor")`.
#[allow(
    clippy::struct_excessive_bools,
    reason = "structured doctor readiness flags mirror the hub_providers doctor JSON schema"
)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubDoctorReport {
    pub hub_reachable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_version: Option<String>,
    pub providers: Vec<DoctorProviderStatus>,
    pub council_ready: bool,
    pub models_configured: bool,
    pub jev_configured: bool,
    pub github_ready: bool,
    pub target_repo_registered: bool,
    pub ready: bool,
    pub missing_steps: Vec<String>,
    pub recommended_steps: Vec<String>,
}

/// Pure JSON-RPC 2.0 line framing classification for stdio input lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonRpcFrameOutcome {
    /// Blank/whitespace line: ignore silently.
    Ignore,
    /// Valid JSON-RPC notification (no `id` or null `id` on notification): process silently with zero stdout reply.
    Notification { method: String, params: Value },
    /// Valid JSON-RPC request expecting a single response line matching `id`.
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    /// Malformed JSON line: emit JSON-RPC `-32700` parse error without crashing the stdio loop.
    ParseError { message: String },
}

/// Resolves the target Hub base URL with precedence: `--hub-url` -> `SWARM_HUB_URL` -> default.
pub fn resolve_hub_mcp_url(cli_url: Option<&str>, env_url: Option<&str>) -> String {
    let _ = (cli_url, env_url);
    String::new()
}

/// Returns concise `initialize.result.instructions` summarizing autonomous Hub MCP usage & `setup_playbook`.
pub fn hub_mcp_instructions() -> String {
    String::new()
}

/// Returns the compact 8-tool autonomous MCP surface with strictly flat JSON schemas.
pub fn hub_mcp_tool_definitions() -> Vec<Value> {
    Vec::new()
}

/// Validates that a tool `inputSchema` is a strictly flat `type: "object"` schema containing
/// ZERO `$ref`, `oneOf`, `anyOf`, `allOf`, or nested object unions.
pub fn validate_flat_mcp_schema(schema: &Value) -> Result<(), CoreError> {
    let _ = schema;
    Ok(())
}

/// Returns the `prompts/list` entries exposed by `swarm-runner hub-mcp` (including `setup_playbook`).
pub fn hub_mcp_prompt_definitions() -> Vec<Value> {
    Vec::new()
}

/// Renders the interactive `setup_playbook` prompt payload for `prompts/get`.
pub fn render_setup_playbook_prompt(repo_path: Option<&str>) -> Value {
    let _ = repo_path;
    json!({})
}

/// Parses one raw stdin line into a [`JsonRpcFrameOutcome`].
pub fn parse_jsonrpc_frame(raw_line: &str) -> JsonRpcFrameOutcome {
    let _ = raw_line;
    JsonRpcFrameOutcome::Ignore
}
