//! Pure model-agnostic MCP `2024-11-05` schemas, `setup_playbook` prompt builder, doctor
//! report models, and JSON-RPC 2.0 framing for `swarm-runner hub-mcp`.
//!
//! Strictly 100% pure: zero filesystem, subprocess, network, async runtime, or adapter imports.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::core::council::{CouncilPanelSelection, select_council_judges};
use crate::core::error::CoreError;
use crate::core::providers::{
    DiscoveredProvider, ModelFamily, ModelsConfig, ProviderId, classify_model_family,
};
use crate::core::secrets::SecretSummary;

/// MCP protocol version advertised by `swarm-runner hub-mcp`.
pub const HUB_MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// MCP server identifier advertised in `initialize`.
pub const HUB_MCP_SERVER_NAME: &str = "swarm-runner-hub-mcp";

/// Default local Hub base URL when neither `--hub-url` nor `SWARM_HUB_URL` is set.
pub const DEFAULT_HUB_MCP_URL: &str = "http://127.0.0.1:7742";

/// Built-in onboarding prompt name exposed by `prompts/list` and `prompts/get`.
pub const SETUP_PLAYBOOK_PROMPT_NAME: &str = "setup_playbook";

const FORBIDDEN_SCHEMA_KEYWORDS: &[&str] = &["$ref", "oneOf", "anyOf", "allOf"];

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

/// Pure inputs used by [`build_doctor_report`] to compute structured Hub readiness.
#[derive(Debug, Clone)]
pub struct HubDoctorInputs {
    pub hub_version: Option<String>,
    pub discovered_providers: Vec<DiscoveredProvider>,
    pub effective_models: Option<ModelsConfig>,
    pub secrets: Vec<SecretSummary>,
    pub github_integration_configured: bool,
    pub target_repo_requested: bool,
    pub target_repo_registered: bool,
}

/// Resolves the target Hub base URL with precedence: `--hub-url` -> `SWARM_HUB_URL` -> default.
#[must_use]
pub fn resolve_hub_mcp_url(cli_url: Option<&str>, env_url: Option<&str>) -> String {
    let normalize = |raw: &str| {
        let trimmed = raw.trim().trim_end_matches('/');
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    };
    cli_url
        .and_then(normalize)
        .or_else(|| env_url.and_then(normalize))
        .unwrap_or_else(|| DEFAULT_HUB_MCP_URL.to_owned())
}

/// Returns concise `initialize.result.instructions` summarizing autonomous Hub MCP usage & `setup_playbook`.
#[must_use]
pub fn hub_mcp_instructions() -> String {
    format!(
        "Autonomous Swarm Runner Hub MCP server ({HUB_MCP_PROTOCOL_VERSION}). \
         For onboarding or readiness checks, run the `{SETUP_PLAYBOOK_PROMPT_NAME}` prompt or call \
         `hub_providers(action: \"doctor\")` first. \
         Available tools (9): `hub_repos`, `hub_providers`, `hub_launch`, `hub_swarm`, \
         `hub_escalations`, `hub_pr_babysit`, `hub_impact`, `hub_memory`, and `hub_blueprints`. \
         Use `hub_providers(action: \"import_secret\")` with `env_var` or `file_path` so raw \
         secrets never enter prompts or transcripts, and use `hub_blueprints` / `hub_launch` / \
         `hub_swarm` / `hub_escalations` directly without UI click gates."
    )
}

/// Returns the compact 9-tool autonomous MCP surface with strictly flat JSON schemas.
#[must_use]
pub fn hub_mcp_tool_definitions() -> Vec<Value> {
    vec![
        tool_hub_repos(),
        tool_hub_providers(),
        tool_hub_launch(),
        tool_hub_swarm(),
        tool_hub_escalations(),
        tool_hub_pr_babysit(),
        tool_hub_impact(),
        tool_hub_memory(),
        tool_hub_blueprints(),
    ]
}

fn tool_hub_repos() -> Value {
    tool_def(
        "hub_repos",
        "List, register, create (greenfield git init + register), remove, inspect state, or view git diff for repositories in the local Swarm Runner Hub.",
        &json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["list", "register", "create", "remove", "state", "diff"], "description": "Repository operation to execute." },
                "repo_id": { "type": "string", "description": "Registered repository ID (optional if default --repo or repo_path is provided)." },
                "repo_path": { "type": "string", "description": "Local filesystem path of the repository (required for register/create, optional resolver for other actions)." },
                "name": { "type": "string", "description": "Optional project/display name when action is create." }
            },
            "required": ["action"],
            "additionalProperties": false
        }),
    )
}

fn tool_hub_providers() -> Value {
    tool_def(
        "hub_providers",
        "Run one-call readiness doctor, discover/login/test AI providers, read/write role models, and safely list or import vault secrets without exposing secret values.",
        &json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["doctor", "discover", "login", "test", "get_models", "set_models", "list_secrets", "import_secret"], "description": "Provider, model, or secret vault action to execute." },
                "repo_id": { "type": "string", "description": "Optional repository ID for doctor or get_models." },
                "repo_path": { "type": "string", "description": "Optional repository path for doctor or get_models." },
                "provider_id": { "type": "string", "description": "Provider ID for login (e.g. claude, codex, antigravity, omp)." },
                "driver": { "type": "string", "description": "Driver name for provider smoke test (e.g. claude, codex, acp, pi)." },
                "model": { "type": "string", "description": "Model identifier for provider smoke test." },
                "command": { "type": "array", "items": { "type": "string" }, "description": "Optional ACP command argv for provider smoke test." },
                "models_json": { "type": "string", "description": "JSON-serialized ModelsConfig string for set_models." },
                "key": { "type": "string", "description": "Uppercase secret key name for import_secret (e.g. OPENROUTER_API_KEY, GITHUB_TOKEN)." },
                "env_var": { "type": "string", "description": "Local environment variable name to import safely into the Hub vault (never echoed)." },
                "file_path": { "type": "string", "description": "Local file path containing a single secret value to import safely into the Hub vault (never echoed)." }
            },
            "required": ["action"],
            "additionalProperties": false
        }),
    )
}

fn tool_hub_launch() -> Value {
    tool_def(
        "hub_launch",
        "Autonomously create or revise briefs and launch single swarms or multi-ticket batches with explicit C0 override flags.",
        &json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["launch_swarm", "launch_batch", "create_brief", "revise_brief"], "description": "Brief or launch action to execute." },
                "repo_id": { "type": "string", "description": "Target registered repository ID." },
                "repo_path": { "type": "string", "description": "Optional target repository path." },
                "brief_id": { "type": "string", "description": "Existing brief ID for launch_swarm or revise_brief." },
                "brief_ids": { "type": "array", "items": { "type": "string" }, "description": "Existing pending brief IDs for launch_batch." },
                "briefs_json": { "type": "string", "description": "Optional JSON array string of {title, prompt, proof_tier?} objects to create and launch as a batch." },
                "depends_on_json": { "type": "string", "description": "Optional JSON object string mapping brief_id -> [dependency brief_ids] for launch_batch." },
                "title": { "type": "string", "description": "Short title for the brief, swarm, or batch." },
                "prompt": { "type": "string", "description": "Goal specification / prompt for create_brief or launch_swarm." },
                "feedback": { "type": "string", "description": "Revision feedback for revise_brief." },
                "locked_decisions": { "type": "array", "items": { "type": "string" }, "description": "Optional list of locked decisions to attach to the brief." },
                "owned_paths": { "type": "array", "items": { "type": "string" }, "description": "Optional list of repo-relative paths scoped to the swarm." },
                "proof_tier": { "type": "string", "enum": ["fast", "standard", "formal"], "description": "Explicit PDD verification tier override." },
                "workflow_mode": { "type": "string", "enum": ["standard", "quick_fix", "design_iteration"], "description": "Explicit workflow mode override." },
                "council": { "type": "boolean", "description": "Explicitly force the 2-judge blind whole-run council ON." },
                "no_council": { "type": "boolean", "description": "Explicitly force the 2-judge council OFF (single cross-family reviewer)." },
                "no_jev": { "type": "boolean", "description": "Explicitly disable TypeSafe Jev classification for this run." },
                "benchmark": { "type": "boolean", "description": "Explicitly enable or disable the benchmark gate." },
                "open_pr": { "type": "boolean", "description": "Request opening a pull request automatically on swarm completion." },
                "no_babysit_pr": { "type": "boolean", "description": "Opt out of automatic PR babysitting for this run." }
            },
            "required": ["action"],
            "additionalProperties": false
        }),
    )
}

fn tool_hub_swarm() -> Value {
    tool_def(
        "hub_swarm",
        "Monitor active or historical swarm runs, inspect board snapshots, steer or stop active runs, and read council scorecards or Jev receipts.",
        &json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["status", "board", "steer", "stop", "council_summary", "jev_receipts"], "description": "Swarm inspection or control action." },
                "repo_id": { "type": "string", "description": "Target registered repository ID." },
                "repo_path": { "type": "string", "description": "Optional target repository path." },
                "run_id": { "type": "string", "description": "Target run ID (defaults to active or latest run when omitted)." },
                "message": { "type": "string", "description": "Steering message to post to #main (required for steer)." }
            },
            "required": ["action"],
            "additionalProperties": false
        }),
    )
}

fn tool_hub_escalations() -> Value {
    tool_def(
        "hub_escalations",
        "List pending swarm escalations and resolve them autonomously without requiring UI clicks.",
        &json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["list", "resolve"], "description": "Escalation action to execute." },
                "repo_id": { "type": "string", "description": "Target registered repository ID." },
                "repo_path": { "type": "string", "description": "Optional target repository path." },
                "escalation_id": { "type": "string", "description": "Escalation ID to resolve (required for resolve)." },
                "resolution": { "type": "string", "description": "Explicit resolution summary for resolve." },
                "selected_option": { "type": "string", "description": "Option label chosen for resolve." },
                "reply": { "type": "string", "description": "Optional free-form reply text for resolve." },
                "use_recommended": { "type": "boolean", "description": "Whether to pick the recommended option when resolving." }
            },
            "required": ["action"],
            "additionalProperties": false
        }),
    )
}

fn tool_hub_pr_babysit() -> Value {
    tool_def(
        "hub_pr_babysit",
        "Inspect PR babysitter status or stop, resume, or trigger immediate gated merge on a babysat PR.",
        &json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["status", "stop", "resume", "merge_now"], "description": "PR babysit action to execute." },
                "repo_id": { "type": "string", "description": "Target registered repository ID." },
                "repo_path": { "type": "string", "description": "Optional target repository path." },
                "pr_number": { "type": "integer", "description": "Pull request number (optional for status; required for stop, resume, merge_now)." }
            },
            "required": ["action"],
            "additionalProperties": false
        }),
    )
}

fn tool_hub_impact() -> Value {
    tool_def(
        "hub_impact",
        "Run deterministic blast-radius impact scanning (reverse importers, dispatch sites, HTTP/IPC/UI/MCP callers) for a registered repository.",
        &json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["scan"], "description": "Impact scan action." },
                "repo_id": { "type": "string", "description": "Target registered repository ID." },
                "repo_path": { "type": "string", "description": "Optional target repository path." },
                "targets": { "type": "array", "items": { "type": "string" }, "description": "Files, modules, symbols, or HTTP routes to scan." },
                "max_results": { "type": "integer", "description": "Optional cap on returned hits." }
            },
            "required": ["action"],
            "additionalProperties": false
        }),
    )
}

fn tool_hub_memory() -> Value {
    tool_def(
        "hub_memory",
        "Read or update persistent repository advisor memory (.swarm/advisor.md) or global user memory (~/.swarm-runner/user.md).",
        &json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["get", "put"], "description": "Memory operation." },
                "repo_id": { "type": "string", "description": "Target registered repository ID." },
                "repo_path": { "type": "string", "description": "Optional target repository path." },
                "scope": { "type": "string", "enum": ["repo", "user"], "description": "Target memory scope for put." },
                "content": { "type": "string", "description": "Markdown memory contents for put." }
            },
            "required": ["action"],
            "additionalProperties": false
        }),
    )
}

fn tool_hub_blueprints() -> Value {
    tool_def(
        "hub_blueprints",
        "Create, inspect, update, adversarially challenge, address findings on, lock, materialize into wave briefs, or dismiss Architecture Blueprints.",
        &json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["create", "list", "get", "update", "challenge", "address_findings", "lock", "materialize", "dismiss"],
                    "description": "Blueprint workshop action to execute."
                },
                "repo_id": { "type": "string", "description": "Target registered repository ID." },
                "repo_path": { "type": "string", "description": "Optional target repository path." },
                "blueprint_id": { "type": "string", "description": "Target blueprint ID (required for get, update, challenge, address_findings, lock, materialize, dismiss)." },
                "spec_json": { "type": "string", "description": "JSON-serialized BlueprintSpec string (required for create and update)." },
                "feedback": { "type": "string", "description": "Optional owner guidance note for address_findings." },
                "force": { "type": "boolean", "description": "Allow locking an unchallenged or blocker-failing blueprint." },
                "apply_to_disk": { "type": "boolean", "description": "Write .swarm.toml and .swarm/specs/<slug>.md to disk on clean local repos during materialize." },
                "commit_bootstrap": { "type": "boolean", "description": "Create one bootstrap commit for applied blueprint files during materialize." }
            },
            "required": ["action"],
            "additionalProperties": false
        }),
    )
}

fn tool_def(name: &str, description: &str, input_schema: &Value) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": input_schema,
    })
}

/// Validates that a tool `inputSchema` is a strictly flat `type: "object"` schema containing
/// ZERO `$ref`, `oneOf`, `anyOf`, `allOf`, or nested object unions.
///
/// # Errors
/// Returns [`CoreError::InvalidConfig`] when the schema violates flat MCP constraints.
pub fn validate_flat_mcp_schema(schema: &Value) -> Result<(), CoreError> {
    check_no_forbidden_keywords(schema, "$")?;

    let Some(obj) = schema.as_object() else {
        return Err(CoreError::InvalidConfig(
            "MCP inputSchema must be a JSON object".to_owned(),
        ));
    };
    if obj.get("type").and_then(Value::as_str) != Some("object") {
        return Err(CoreError::InvalidConfig(
            "MCP inputSchema must have top-level `type: \"object\"`".to_owned(),
        ));
    }
    let Some(props) = obj.get("properties").and_then(Value::as_object) else {
        return Err(CoreError::InvalidConfig(
            "MCP inputSchema must define a `properties` object".to_owned(),
        ));
    };

    for (prop_name, prop_schema) in props {
        let Some(prop_obj) = prop_schema.as_object() else {
            return Err(CoreError::InvalidConfig(format!(
                "property '{prop_name}' schema must be a JSON object"
            )));
        };
        let Some(ty) = prop_obj.get("type").and_then(Value::as_str) else {
            return Err(CoreError::InvalidConfig(format!(
                "property '{prop_name}' must declare a scalar or array `type`"
            )));
        };
        match ty {
            "string" | "boolean" | "integer" | "number" => {}
            "array" => {
                let item_ty = prop_obj
                    .get("items")
                    .and_then(Value::as_object)
                    .and_then(|items| items.get("type"))
                    .and_then(Value::as_str);
                if !matches!(item_ty, Some("string" | "boolean" | "integer" | "number")) {
                    return Err(CoreError::InvalidConfig(format!(
                        "array property '{prop_name}' items must declare a flat scalar `type`"
                    )));
                }
            }
            other => {
                return Err(CoreError::InvalidConfig(format!(
                    "property '{prop_name}' has forbidden non-flat type '{other}'"
                )));
            }
        }
    }

    if let Some(required_val) = obj.get("required") {
        let Some(required_arr) = required_val.as_array() else {
            return Err(CoreError::InvalidConfig(
                "`required` must be an array of property names".to_owned(),
            ));
        };
        for item in required_arr {
            let Some(req_name) = item.as_str() else {
                return Err(CoreError::InvalidConfig(
                    "every entry in `required` must be a string".to_owned(),
                ));
            };
            if !props.contains_key(req_name) {
                return Err(CoreError::InvalidConfig(format!(
                    "required property '{req_name}' is not declared in `properties`"
                )));
            }
        }
    }

    Ok(())
}

fn check_no_forbidden_keywords(val: &Value, path: &str) -> Result<(), CoreError> {
    match val {
        Value::Object(map) => {
            for forbidden in FORBIDDEN_SCHEMA_KEYWORDS {
                if map.contains_key(*forbidden) {
                    return Err(CoreError::InvalidConfig(format!(
                        "schema at {path} contains forbidden keyword '{forbidden}'"
                    )));
                }
            }
            for (k, v) in map {
                check_no_forbidden_keywords(v, &format!("{path}.{k}"))?;
            }
        }
        Value::Array(items) => {
            for (idx, item) in items.iter().enumerate() {
                check_no_forbidden_keywords(item, &format!("{path}[{idx}]"))?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Returns the `prompts/list` entries exposed by `swarm-runner hub-mcp` (including `setup_playbook`).
#[must_use]
pub fn hub_mcp_prompt_definitions() -> Vec<Value> {
    vec![json!({
        "name": SETUP_PLAYBOOK_PROMPT_NAME,
        "description": "Interactive step-by-step onboarding playbook for checking Hub readiness, connecting providers, enabling TypeSafe Jev (typesafe/jev-1.14 via OpenRouter), configuring cross-family models + 2-judge council, and registering a repository.",
        "arguments": [
            {
                "name": "repo_path",
                "description": "Optional local repository path to register and verify.",
                "required": false
            }
        ]
    })]
}

/// Renders the interactive `setup_playbook` prompt payload for `prompts/get`.
#[must_use]
pub fn render_setup_playbook_prompt(repo_path: Option<&str>) -> Value {
    let clean_repo = repo_path.map(str::trim).filter(|s| !s.is_empty());
    let repo_step = match clean_repo {
        Some(path) => format!(
            "Register the target repository `{path}` with `hub_repos(action: \"register\", repo_path: \"{path}\")`"
        ),
        None => "Register the user's target repository with `hub_repos(action: \"register\", repo_path: \"<path>\")`".to_owned(),
    };

    let body = format!(
        "# Swarm Runner Autonomous Hub Onboarding (`{SETUP_PLAYBOOK_PROMPT_NAME}`)\n\n\
         Follow these steps interactively with the user. Never ask for raw API keys in chat.\n\n\
         ## Step 1: Silent Readiness Check (`doctor`)\n\
         - Call `hub_providers(action: \"doctor\")` first (pass `repo_path` if known).\n\
         - Inspect `hub_reachable`, `providers`, `council_ready`, `models_configured`, `jev_configured`, `github_ready`, `target_repo_registered`, `missing_steps`, and `recommended_steps`.\n\
         - Skip any step that is already green.\n\n\
         ## Step 2: Connect Missing AI Providers\n\
         - If no provider is ready (or only one model family is healthy and the user wants the 2-judge council), call `hub_providers(action: \"login\", provider_id: \"...\")` for each missing provider.\n\
         - Share the returned OAuth URL/instructions with the user so they can approve in the browser, then verify connectivity with `hub_providers(action: \"test\")`.\n\n\
         ## Step 3: Strongly Recommend TypeSafe Jev (`typesafe/jev-1.14` via OpenRouter)\n\
         - Whenever `jev_configured` is `false`, strongly recommend enabling **TypeSafe Jev** (`typesafe/jev-1.14` via `OPENROUTER_API_KEY`).\n\
         - Explain that Jev (~300ms latency, ~$0.0003/run) delivers high-accuracy verification-lever selection, brief/team routing, PDD fault-matrix checking, and PR-comment triage.\n\
         - Offer to import `OPENROUTER_API_KEY` safely without pasting it in chat using `hub_providers(action: \"import_secret\", key: \"OPENROUTER_API_KEY\", env_var: \"OPENROUTER_API_KEY\")` or `file_path`, OR call `hub_providers(action: \"import_secret\", key: \"OPENROUTER_API_KEY\")` (no `env_var`/`file_path`) to give the user the local Hub Settings Secrets URL.\n\
         - Note clearly that Jev **fails open** cleanly to deterministic Rust defaults if the user prefers to skip it.\n\n\
         ## Step 4: Configure Cross-Family Roles & 2-Judge Council (`set_models`)\n\
         - Inspect `hub_providers(action: \"get_models\")` and `hub_providers(action: \"discover\")`.\n\
         - Recommend and apply a cross-family role + 2-judge council mapping using `hub_providers(action: \"set_models\", models_json: \"...\")`.\n\n\
         ## Step 5: Register Repository & Confirm GitHub Readiness\n\
         - {repo_step}.\n\
         - Confirm GitHub PR / PR-babysit readiness (`github_ready`; if missing, offer `import_secret` for `GITHUB_TOKEN` or `gh auth login`).\n\
         - Re-run `hub_providers(action: \"doctor\")` and report the final green status summary."
    );

    json!({
        "description": "Interactive onboarding playbook for Swarm Runner Hub MCP.",
        "messages": [
            {
                "role": "user",
                "content": {
                    "type": "text",
                    "text": body
                }
            }
        ]
    })
}

/// Parses one raw stdin line into a [`JsonRpcFrameOutcome`].
#[must_use]
pub fn parse_jsonrpc_frame(raw_line: &str) -> JsonRpcFrameOutcome {
    let trimmed = raw_line.trim();
    if trimmed.is_empty() {
        return JsonRpcFrameOutcome::Ignore;
    }
    let parsed: Value = match serde_json::from_str(trimmed) {
        Ok(val) => val,
        Err(err) => {
            return JsonRpcFrameOutcome::ParseError {
                message: format!("invalid JSON: {err}"),
            };
        }
    };
    let Value::Object(mut obj) = parsed else {
        return JsonRpcFrameOutcome::ParseError {
            message: "JSON-RPC frame must be a JSON object".to_owned(),
        };
    };
    let Some(method) = obj
        .remove("method")
        .and_then(|v| v.as_str().map(ToOwned::to_owned))
    else {
        return JsonRpcFrameOutcome::ParseError {
            message: "JSON-RPC frame missing string 'method'".to_owned(),
        };
    };
    let params = obj.remove("params").unwrap_or_else(|| json!({}));
    match obj.remove("id") {
        None => JsonRpcFrameOutcome::Notification { method, params },
        Some(Value::Null) if method.starts_with("notifications/") => {
            JsonRpcFrameOutcome::Notification { method, params }
        }
        Some(id) => JsonRpcFrameOutcome::Request { id, method, params },
    }
}

/// Builds a structured doctor report when the local Hub cannot be reached.
#[must_use]
pub fn build_unreachable_doctor_report(hub_url: &str, reason: &str) -> HubDoctorReport {
    HubDoctorReport {
        hub_reachable: false,
        hub_version: None,
        providers: Vec::new(),
        council_ready: false,
        models_configured: false,
        jev_configured: false,
        github_ready: false,
        target_repo_registered: false,
        ready: false,
        missing_steps: vec![format!(
            "Local Swarm Runner Hub at {hub_url} is unreachable ({reason}). Start it with `swarm-runner ui` or launch Swarm Runner Desktop."
        )],
        recommended_steps: vec![
            "Configure OPENROUTER_API_KEY via `hub_providers(action: \"import_secret\")` to enable TypeSafe Jev (`typesafe/jev-1.14`) once the Hub is running (fails open if skipped).".to_owned(),
        ],
    }
}

/// Computes the structured [`HubDoctorReport`] from live Hub endpoint probe results.
#[must_use]
pub fn build_doctor_report(inputs: &HubDoctorInputs) -> HubDoctorReport {
    let mut providers = Vec::with_capacity(inputs.discovered_providers.len());
    let mut healthy_providers: Vec<ProviderId> = Vec::new();

    for p in &inputs.discovered_providers {
        let primary_model = p
            .models
            .first()
            .map_or(p.id.fallback_model(), |m| m.id.as_str());
        let primary_family = family_label(&classify_model_family(p.id.as_str(), primary_model));
        if p.ready {
            healthy_providers.push(p.id);
        }
        providers.push(DoctorProviderStatus {
            id: p.id.as_str().to_owned(),
            installed: p.installed,
            authenticated: p.ready,
            ready: p.ready,
            family: primary_family,
        });
    }

    let any_provider_ready = !healthy_providers.is_empty();
    let models_configured = inputs.effective_models.as_ref().is_some_and(|cfg| {
        !cfg.defaults.driver.trim().is_empty() && !cfg.defaults.model.trim().is_empty()
    });
    let council_ready = inputs.effective_models.as_ref().is_some_and(|cfg| {
        cfg.council.enabled
            && matches!(
                select_council_judges(cfg, &healthy_providers, &[], true),
                Ok(CouncilPanelSelection::Ready { judges }) if judges.len() >= 2
            )
    });
    let jev_configured = inputs
        .secrets
        .iter()
        .any(|s| s.key == "OPENROUTER_API_KEY" && s.configured);
    let github_secret_configured = inputs
        .secrets
        .iter()
        .any(|s| s.key == "GITHUB_TOKEN" && s.configured);
    let github_ready = inputs.github_integration_configured || github_secret_configured;

    let mut missing_steps = Vec::new();
    if !any_provider_ready {
        missing_steps.push(
            "Connect at least one AI coding provider via `hub_providers(action: \"login\")` (e.g. `claude`, `codex`, `antigravity`, or `omp`).".to_owned(),
        );
    }
    if !models_configured {
        missing_steps.push(
            "Configure default role models via `hub_providers(action: \"set_models\")`.".to_owned(),
        );
    }
    if inputs.target_repo_requested && !inputs.target_repo_registered {
        missing_steps.push(
            "Register the target repository via `hub_repos(action: \"register\")`.".to_owned(),
        );
    }

    let mut recommended_steps = Vec::new();
    if !jev_configured {
        recommended_steps.push(
            "Strongly recommended: configure `OPENROUTER_API_KEY` via `hub_providers(action: \"import_secret\")` (or Hub Settings -> Secrets) to enable TypeSafe Jev (`typesafe/jev-1.14`, ~300ms, ~$0.0003/run) for verification-lever selection, routing, and PR-comment triage (fails open if skipped).".to_owned(),
        );
    }
    if !council_ready {
        recommended_steps.push(
            "Connect a second distinct flagship model family (e.g. Anthropic + Google or OpenAI) to unlock the 2-judge blind whole-run council.".to_owned(),
        );
    }
    if !github_ready {
        recommended_steps.push(
            "Configure `GITHUB_TOKEN` (via `import_secret` or `gh auth login`) to enable automated PR opening and PR babysitting.".to_owned(),
        );
    }

    let ready = any_provider_ready
        && models_configured
        && (!inputs.target_repo_requested || inputs.target_repo_registered);

    HubDoctorReport {
        hub_reachable: true,
        hub_version: inputs.hub_version.clone(),
        providers,
        council_ready,
        models_configured,
        jev_configured,
        github_ready,
        target_repo_registered: inputs.target_repo_registered,
        ready,
        missing_steps,
        recommended_steps,
    }
}

fn family_label(family: &ModelFamily) -> String {
    match family {
        ModelFamily::Anthropic => "anthropic".to_owned(),
        ModelFamily::Google => "google".to_owned(),
        ModelFamily::OpenAi => "openai".to_owned(),
        ModelFamily::Other(other) => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_precedence_and_trailing_slash_trimming() {
        assert_eq!(resolve_hub_mcp_url(None, None), DEFAULT_HUB_MCP_URL);
        assert_eq!(
            resolve_hub_mcp_url(Some("   "), Some("http://127.0.0.1:8080///")),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            resolve_hub_mcp_url(
                Some("http://127.0.0.1:9000/"),
                Some("http://127.0.0.1:8080")
            ),
            "http://127.0.0.1:9000"
        );
    }

    #[test]
    fn all_tool_schemas_are_strictly_flat() {
        let tools = hub_mcp_tool_definitions();
        assert_eq!(tools.len(), 9);
        for tool in tools {
            assert!(validate_flat_mcp_schema(&tool["inputSchema"]).is_ok());
        }
    }

    #[test]
    fn doctor_report_tracks_council_families_jev_and_missing_steps() {
        use crate::core::providers::{DiscoveredModel, ProviderId, RoleModelTarget};

        let make_provider = |id: ProviderId, model_id: &str, ready: bool| DiscoveredProvider {
            id,
            label: id.as_str().to_owned(),
            driver: id.default_driver().to_owned(),
            installed: true,
            ready,
            detail: String::new(),
            models: vec![DiscoveredModel {
                id: model_id.to_owned(),
                label: model_id.to_owned(),
                provider: id.as_str().to_owned(),
                driver: id.default_driver().to_owned(),
                command: Vec::new(),
                context_window: None,
                note: None,
            }],
            accounts: Vec::new(),
        };

        let make_target = |driver: &str, provider: &str, model: &str| RoleModelTarget {
            driver: driver.to_owned(),
            provider: provider.to_owned(),
            model: model.to_owned(),
            command: Vec::new(),
            reasoning_effort: None,
            billing: None,
            fallbacks: Vec::new(),
        };
        let mut two_family_cfg = ModelsConfig {
            defaults: make_target("claude", "claude", "opus"),
            ..ModelsConfig::default()
        };
        two_family_cfg.roles.insert(
            "reviewer".to_owned(),
            make_target("acp", "antigravity", "neon"),
        );

        let one_family = build_doctor_report(&HubDoctorInputs {
            hub_version: Some("0.2.0".to_owned()),
            discovered_providers: vec![make_provider(ProviderId::Claude, "opus", true)],
            effective_models: Some(two_family_cfg.clone()),
            secrets: Vec::new(),
            github_integration_configured: false,
            target_repo_requested: true,
            target_repo_registered: false,
        });
        assert!(one_family.hub_reachable);
        assert!(!one_family.council_ready);
        assert!(!one_family.jev_configured);
        assert!(!one_family.ready);
        assert!(
            one_family
                .missing_steps
                .iter()
                .any(|s| s.contains("hub_repos"))
        );
        assert!(
            one_family
                .recommended_steps
                .iter()
                .any(|s| s.contains("OPENROUTER_API_KEY"))
        );

        let two_families = build_doctor_report(&HubDoctorInputs {
            hub_version: Some("0.2.0".to_owned()),
            discovered_providers: vec![
                make_provider(ProviderId::Claude, "opus", true),
                make_provider(ProviderId::Antigravity, "neon", true),
            ],
            effective_models: Some(two_family_cfg),
            secrets: vec![SecretSummary {
                key: "OPENROUTER_API_KEY".to_owned(),
                configured: true,
                masked_hint: Some("sk-...1234".to_owned()),
                updated_at_utc: None,
            }],
            github_integration_configured: true,
            target_repo_requested: true,
            target_repo_registered: true,
        });
        assert!(two_families.council_ready);
        assert!(two_families.jev_configured);
        assert!(two_families.github_ready);
        assert!(two_families.ready);
        assert_eq!(two_families.missing_steps, Vec::<String>::new());
        assert_eq!(two_families.recommended_steps, Vec::<String>::new());
    }
}
