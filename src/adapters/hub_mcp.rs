//! Autonomous model-agnostic stdio MCP (`2024-11-05`) server proxying the local Swarm Runner Hub
//! REST API for external orchestrators (Hermes, Claude Code, Codex, custom MCP clients).

use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;

use reqwest::Method;
use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

use crate::adapters::platform::canonicalize;
use crate::core::hub_mcp::{
    HUB_MCP_PROTOCOL_VERSION, HUB_MCP_SERVER_NAME, HubDoctorInputs, JsonRpcFrameOutcome,
    SETUP_PLAYBOOK_PROMPT_NAME, build_doctor_report, build_unreachable_doctor_report,
    hub_mcp_instructions, hub_mcp_prompt_definitions, hub_mcp_tool_definitions,
    parse_jsonrpc_frame, render_setup_playbook_prompt,
};
use crate::core::providers::{ModelsConfig, ProviderCatalog};
use crate::core::secrets::{
    SecretSummary, redact_text_with_secrets, validate_secret_key, validate_secret_value,
};

const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const DOCTOR_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Error)]
pub enum HubMcpError {
    #[error("I/O error in hub-mcp stdio loop: {0}")]
    Io(#[from] io::Error),
    #[error("HTTP proxy error calling local Hub: {0}")]
    Http(#[from] reqwest::Error),
    #[error("hub-mcp operation not implemented: {0}")]
    Unimplemented(&'static str),
}

struct ToolOutcome {
    is_error: bool,
    payload: Value,
}

impl ToolOutcome {
    fn ok(payload: Value) -> Self {
        Self {
            is_error: false,
            payload,
        }
    }

    fn err(message: impl Into<String>) -> Self {
        Self {
            is_error: true,
            payload: json!({ "error": message.into() }),
        }
    }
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
    #[must_use]
    pub fn new(hub_url: impl Into<String>, default_repo: Option<String>) -> Self {
        let normalized = hub_url.into().trim().trim_end_matches('/').to_owned();
        let client = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            hub_url: normalized,
            default_repo: default_repo
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            client,
        }
    }

    /// Returns the configured Hub base URL.
    #[must_use]
    pub fn hub_url(&self) -> &str {
        &self.hub_url
    }

    /// Returns the optional default repository context (`--repo`).
    #[must_use]
    pub fn default_repo(&self) -> Option<&str> {
        self.default_repo.as_deref()
    }

    /// Handles one newline-delimited JSON-RPC 2.0 frame.
    ///
    /// Returns `None` for blank lines and JSON-RPC notifications (zero stdout output), and
    /// `Some(json_line)` for requests and `-32700` parse errors.
    pub async fn handle_line(&self, line: &str) -> Option<String> {
        match parse_jsonrpc_frame(line) {
            JsonRpcFrameOutcome::Ignore | JsonRpcFrameOutcome::Notification { .. } => None,
            JsonRpcFrameOutcome::ParseError { message } => {
                Some(encode_jsonrpc_error(&Value::Null, -32700, &message))
            }
            JsonRpcFrameOutcome::Request { id, method, params } => {
                Some(self.handle_request(&id, &method, &params).await)
            }
        }
    }

    /// Runs the newline-delimited JSON-RPC 2.0 loop over arbitrary async reader/writer streams
    /// (stdio in production, in-memory duplex/buffers in integration tests).
    ///
    /// # Errors
    /// Returns [`HubMcpError::Io`] if reading from `reader` or writing/flushing `writer` fails.
    pub async fn run_stdio<R, W>(&self, mut reader: R, mut writer: W) -> Result<(), HubMcpError>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut buf = String::new();
        loop {
            buf.clear();
            let n = reader.read_line(&mut buf).await?;
            if n == 0 {
                break;
            }
            if let Some(reply) = self.handle_line(&buf).await {
                writer.write_all(reply.as_bytes()).await?;
                writer.write_all(b"\n").await?;
                writer.flush().await?;
            }
        }
        Ok(())
    }

    async fn handle_request(&self, id: &Value, method: &str, params: &Value) -> String {
        match method {
            "initialize" => encode_jsonrpc_result(
                id,
                &json!({
                    "protocolVersion": HUB_MCP_PROTOCOL_VERSION,
                    "capabilities": {
                        "tools": { "listChanged": false },
                        "prompts": { "listChanged": false }
                    },
                    "serverInfo": {
                        "name": HUB_MCP_SERVER_NAME,
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "instructions": hub_mcp_instructions()
                }),
            ),
            "ping" => encode_jsonrpc_result(id, &json!({})),
            "tools/list" => {
                encode_jsonrpc_result(id, &json!({ "tools": hub_mcp_tool_definitions() }))
            }
            "tools/call" => {
                let Some(tool_name) = params.get("name").and_then(Value::as_str) else {
                    return encode_jsonrpc_error(id, -32602, "tools/call missing string `name`");
                };
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let outcome = self.dispatch_tool(tool_name, &args).await;
                let text = serde_json::to_string_pretty(&outcome.payload)
                    .unwrap_or_else(|_| outcome.payload.to_string());
                encode_jsonrpc_result(
                    id,
                    &json!({
                        "content": [{ "type": "text", "text": text }],
                        "structuredContent": outcome.payload,
                        "isError": outcome.is_error
                    }),
                )
            }
            "prompts/list" => {
                encode_jsonrpc_result(id, &json!({ "prompts": hub_mcp_prompt_definitions() }))
            }
            "prompts/get" => {
                let Some(prompt_name) = params.get("name").and_then(Value::as_str) else {
                    return encode_jsonrpc_error(id, -32602, "prompts/get missing string `name`");
                };
                if prompt_name == SETUP_PLAYBOOK_PROMPT_NAME {
                    let repo_path = params
                        .pointer("/arguments/repo_path")
                        .and_then(Value::as_str)
                        .or(self.default_repo.as_deref());
                    encode_jsonrpc_result(id, &render_setup_playbook_prompt(repo_path))
                } else {
                    encode_jsonrpc_error(id, -32602, &format!("unknown prompt '{prompt_name}'"))
                }
            }
            _ => encode_jsonrpc_error(id, -32601, &format!("method not found: {method}")),
        }
    }

    async fn dispatch_tool(&self, name: &str, args: &Value) -> ToolOutcome {
        let Some(action) = opt_str(args, "action") else {
            return ToolOutcome::err(format!("tool '{name}' requires string field `action`"));
        };
        match name {
            "hub_repos" => self.tool_repos(action, args).await,
            "hub_providers" => self.tool_providers(action, args).await,
            "hub_launch" => self.tool_launch(action, args).await,
            "hub_swarm" => self.tool_swarm(action, args).await,
            "hub_escalations" => self.tool_escalations(action, args).await,
            "hub_pr_babysit" => self.tool_pr_babysit(action, args).await,
            "hub_impact" => self.tool_impact(action, args).await,
            "hub_memory" => self.tool_memory(action, args).await,
            "hub_blueprints" => self.tool_blueprints(action, args).await,
            _ => ToolOutcome::err(format!("unknown tool '{name}'")),
        }
    }

    async fn tool_repos(&self, action: &str, args: &Value) -> ToolOutcome {
        match action {
            "list" => self.proxy_result(self.req_json(Method::GET, "/api/repos", None).await),
            "register" => {
                let Some(path) = opt_str(args, "repo_path").or(self.default_repo.as_deref()) else {
                    return ToolOutcome::err("hub_repos(register) requires `repo_path`");
                };
                self.proxy_result(
                    self.req_json(Method::POST, "/api/repos", Some(&json!({ "path": path })))
                        .await,
                )
            }
            "create" => {
                let Some(path) = opt_str(args, "repo_path").or(self.default_repo.as_deref()) else {
                    return ToolOutcome::err("hub_repos(create) requires `repo_path`");
                };
                let mut body = json!({ "path": path });
                if let Some(name) = opt_str(args, "name") {
                    body["name"] = json!(name);
                }
                self.proxy_result(
                    self.req_json(Method::POST, "/api/repos/create", Some(&body))
                        .await,
                )
            }
            "remove" => {
                let repo_id = match self.resolve_repo_id(args).await {
                    Ok(id) => id,
                    Err(e) => return ToolOutcome::err(e),
                };
                let path = format!("/api/repos/{}", encode_seg(&repo_id));
                self.proxy_result(self.req_json(Method::DELETE, &path, None).await)
            }
            "state" => {
                let repo_id = match self.resolve_repo_id(args).await {
                    Ok(id) => id,
                    Err(e) => return ToolOutcome::err(e),
                };
                let path = format!("/api/repos/{}/state", encode_seg(&repo_id));
                self.proxy_result(self.req_json(Method::GET, &path, None).await)
            }
            "diff" => {
                let repo_id = match self.resolve_repo_id(args).await {
                    Ok(id) => id,
                    Err(e) => return ToolOutcome::err(e),
                };
                let path = format!("/api/repos/{}/diff", encode_seg(&repo_id));
                self.proxy_result(self.req_json(Method::GET, &path, None).await)
            }
            other => ToolOutcome::err(format!("unknown hub_repos action '{other}'")),
        }
    }

    async fn tool_providers(&self, action: &str, args: &Value) -> ToolOutcome {
        match action {
            "doctor" => self.run_doctor(args).await,
            "discover" => {
                self.proxy_result(self.req_json(Method::GET, "/api/providers", None).await)
            }
            "login" => {
                let Some(provider_id) = opt_str(args, "provider_id") else {
                    return ToolOutcome::err("hub_providers(login) requires `provider_id`");
                };
                let path = format!("/api/providers/{}/login", encode_seg(provider_id));
                self.proxy_result(self.req_json(Method::POST, &path, None).await)
            }
            "test" => {
                let Some(driver) = opt_str(args, "driver") else {
                    return ToolOutcome::err("hub_providers(test) requires `driver`");
                };
                let Some(model) = opt_str(args, "model") else {
                    return ToolOutcome::err("hub_providers(test) requires `model`");
                };
                let mut body = json!({ "driver": driver, "model": model });
                if let Some(cmd) = opt_string_vec(args, "command") {
                    body["command"] = json!(cmd);
                }
                self.proxy_result(
                    self.req_json(Method::POST, "/api/providers/test", Some(&body))
                        .await,
                )
            }
            "get_models" => {
                let resolved_repo = self.try_resolve_repo_id(args).await;
                let path = match resolved_repo {
                    Some(id) => format!("/api/settings/models?repo_id={}", encode_seg(&id)),
                    None => "/api/settings/models".to_owned(),
                };
                self.proxy_result(self.req_json(Method::GET, &path, None).await)
            }
            "set_models" => {
                let Some(raw) = opt_str(args, "models_json") else {
                    return ToolOutcome::err("hub_providers(set_models) requires `models_json`");
                };
                let parsed: Value = match serde_json::from_str(raw) {
                    Ok(v) => v,
                    Err(e) => {
                        return ToolOutcome::err(format!("invalid `models_json`: {e}"));
                    }
                };
                self.proxy_result(
                    self.req_json(Method::PUT, "/api/settings/models", Some(&parsed))
                        .await,
                )
            }
            "list_secrets" => self.proxy_result(
                self.req_json(Method::GET, "/api/settings/secrets", None)
                    .await,
            ),
            "import_secret" => self.handle_import_secret(args).await,
            other => ToolOutcome::err(format!("unknown hub_providers action '{other}'")),
        }
    }

    async fn run_doctor(&self, args: &Value) -> ToolOutcome {
        let health = match self
            .req_json_timeout(Method::GET, "/health", None, DOCTOR_TIMEOUT)
            .await
        {
            Ok(v) => v,
            Err(err) => {
                let report = build_unreachable_doctor_report(&self.hub_url, &err);
                return ToolOutcome::ok(
                    serde_json::to_value(&report).unwrap_or_else(|_| json!({})),
                );
            }
        };
        let hub_version = health
            .get("version")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);

        let target_hint = opt_str(args, "repo_id")
            .or_else(|| opt_str(args, "repo_path"))
            .or(self.default_repo.as_deref());
        let repos_val = self.req_json(Method::GET, "/api/repos", None).await.ok();
        let matched_repo_id = target_hint.and_then(|hint| {
            repos_val
                .as_ref()
                .and_then(|v| find_repo_id_in_list(v, hint))
        });
        let target_repo_requested = target_hint.is_some();
        let target_repo_registered = if target_repo_requested {
            matched_repo_id.is_some()
        } else {
            repos_val
                .as_ref()
                .and_then(|v| v.get("repos"))
                .and_then(Value::as_array)
                .is_some_and(|arr| !arr.is_empty())
        };

        let models_path = match matched_repo_id.as_deref() {
            Some(id) => format!("/api/settings/models?repo_id={}", encode_seg(id)),
            None => "/api/settings/models".to_owned(),
        };

        let (providers_res, models_res, secrets_res, integrations_res) = tokio::join!(
            self.req_json(Method::GET, "/api/providers", None),
            self.req_json(Method::GET, &models_path, None),
            self.req_json(Method::GET, "/api/settings/secrets", None),
            self.req_json(Method::GET, "/api/settings/integrations", None),
        );

        let discovered_providers = providers_res
            .ok()
            .and_then(|v| serde_json::from_value::<ProviderCatalog>(v).ok())
            .map(|c| c.providers)
            .unwrap_or_default();

        let effective_models = models_res.ok().and_then(|v| {
            let cfg_val = v.get("effective_config").cloned().unwrap_or(v);
            serde_json::from_value::<ModelsConfig>(cfg_val).ok()
        });

        let secrets = secrets_res
            .ok()
            .and_then(|v| v.get("secrets").cloned())
            .and_then(|arr| serde_json::from_value::<Vec<SecretSummary>>(arr).ok())
            .unwrap_or_default();

        let github_integration_configured = integrations_res
            .ok()
            .and_then(|v| v.pointer("/github/configured").and_then(Value::as_bool))
            .unwrap_or(false);

        let report = build_doctor_report(&HubDoctorInputs {
            hub_version,
            discovered_providers,
            effective_models,
            secrets,
            github_integration_configured,
            target_repo_requested,
            target_repo_registered,
        });
        ToolOutcome::ok(serde_json::to_value(&report).unwrap_or_else(|_| json!({})))
    }

    async fn handle_import_secret(&self, args: &Value) -> ToolOutcome {
        let Some(raw_key) = opt_str(args, "key") else {
            return ToolOutcome::err("hub_providers(import_secret) requires `key`");
        };
        // Validate the key name strictly BEFORE touching any local env var or file so an error
        // path can never inspect or leak secret bytes.
        let valid_key = match validate_secret_key(raw_key) {
            Ok(k) => k,
            Err(err) => return ToolOutcome::err(err.to_string()),
        };

        let env_var = opt_str(args, "env_var");
        let file_path = opt_str(args, "file_path");

        if env_var.is_none() && file_path.is_none() {
            let settings_url = format!("{}/?settings=secrets", self.hub_url);
            return ToolOutcome::ok(json!({
                "imported": false,
                "mode": "interactive_url",
                "key": valid_key,
                "settings_url": settings_url,
                "instructions": format!(
                    "Open {settings_url} in your browser to save `{valid_key}` directly in the local Hub vault without placing the secret in chat."
                )
            }));
        }

        let (source, raw_val) = if let Some(var_name) = env_var {
            match std::env::var(var_name) {
                Ok(val) => ("env_var", val),
                Err(_) => {
                    return ToolOutcome::err(format!(
                        "environment variable '{var_name}' is not set in the hub-mcp process"
                    ));
                }
            }
        } else if let Some(path) = file_path {
            match fs::read_to_string(path) {
                Ok(val) => ("file_path", val),
                Err(err) => {
                    return ToolOutcome::err(format!("failed to read secret file '{path}': {err}"));
                }
            }
        } else {
            return ToolOutcome::err("missing `env_var` or `file_path`");
        };

        let trimmed = raw_val.trim();
        let valid_value = match validate_secret_value(trimmed) {
            Ok(v) => v,
            Err(err) => return ToolOutcome::err(err.to_string()),
        };

        let body = json!({ "key": valid_key, "value": valid_value });
        match self
            .req_json(Method::PUT, "/api/settings/secrets", Some(&body))
            .await
        {
            Ok(resp) => {
                let mut out = json!({
                    "imported": true,
                    "source": source,
                    "key": valid_key,
                    "summary": resp.get("summary").cloned().unwrap_or(Value::Null),
                });
                scrub_value_secret(&mut out, &valid_value);
                ToolOutcome::ok(out)
            }
            Err(err) => {
                let safe_err = redact_text_with_secrets(&err, &[valid_value.as_str()]);
                ToolOutcome::err(safe_err)
            }
        }
    }

    async fn tool_launch(&self, action: &str, args: &Value) -> ToolOutcome {
        let repo_id = match self.resolve_repo_id(args).await {
            Ok(id) => id,
            Err(e) => return ToolOutcome::err(e),
        };
        let repo_seg = encode_seg(&repo_id);
        match action {
            "create_brief" => {
                let Some(title) = opt_str(args, "title") else {
                    return ToolOutcome::err("hub_launch(create_brief) requires `title`");
                };
                let Some(prompt) = opt_str(args, "prompt") else {
                    return ToolOutcome::err("hub_launch(create_brief) requires `prompt`");
                };
                let mut body = json!({
                    "title": title,
                    "goal": prompt,
                });
                copy_optional_fields(
                    args,
                    &mut body,
                    &[
                        "locked_decisions",
                        "proof_tier",
                        "workflow_mode",
                        "benchmark",
                    ],
                );
                let path = format!("/api/repos/{repo_seg}/briefs");
                self.proxy_result(self.req_json(Method::POST, &path, Some(&body)).await)
            }
            "revise_brief" => {
                let Some(brief_id) = opt_str(args, "brief_id") else {
                    return ToolOutcome::err("hub_launch(revise_brief) requires `brief_id`");
                };
                let feedback = opt_str(args, "feedback").unwrap_or_default();
                let path = format!(
                    "/api/repos/{repo_seg}/briefs/{}/revise",
                    encode_seg(brief_id)
                );
                self.proxy_result(
                    self.req_json(Method::POST, &path, Some(&json!({ "feedback": feedback })))
                        .await,
                )
            }
            "launch_swarm" => {
                let mut body = json!({});
                copy_optional_fields(
                    args,
                    &mut body,
                    &[
                        "brief_id",
                        "title",
                        "prompt",
                        "locked_decisions",
                        "owned_paths",
                        "proof_tier",
                        "workflow_mode",
                        "council",
                        "no_council",
                        "no_jev",
                        "benchmark",
                        "open_pr",
                        "no_babysit_pr",
                    ],
                );
                let path = format!("/api/repos/{repo_seg}/swarm/launch");
                self.proxy_result(self.req_json(Method::POST, &path, Some(&body)).await)
            }
            "launch_batch" => self.handle_launch_batch(&repo_seg, args).await,
            other => ToolOutcome::err(format!("unknown hub_launch action '{other}'")),
        }
    }

    async fn handle_launch_batch(&self, repo_seg: &str, args: &Value) -> ToolOutcome {
        let mut brief_ids = opt_string_vec(args, "brief_ids").unwrap_or_default();
        if let Some(raw_briefs) = opt_str(args, "briefs_json") {
            let specs: Vec<Value> = match serde_json::from_str(raw_briefs) {
                Ok(v) => v,
                Err(e) => return ToolOutcome::err(format!("invalid `briefs_json`: {e}")),
            };
            let create_path = format!("/api/repos/{repo_seg}/briefs");
            for spec in specs {
                match self.req_json(Method::POST, &create_path, Some(&spec)).await {
                    Ok(created) => {
                        if let Some(id) = created.get("id").and_then(Value::as_str) {
                            brief_ids.push(id.to_owned());
                        }
                    }
                    Err(e) => return ToolOutcome::err(e),
                }
            }
        }
        if brief_ids.is_empty() {
            return ToolOutcome::err(
                "hub_launch(launch_batch) requires non-empty `brief_ids` or `briefs_json`",
            );
        }
        let mut body = json!({ "brief_ids": brief_ids });
        copy_optional_fields(
            args,
            &mut body,
            &[
                "title",
                "council",
                "no_council",
                "no_jev",
                "benchmark",
                "open_pr",
                "no_babysit_pr",
            ],
        );
        if let Some(raw_deps) = opt_str(args, "depends_on_json") {
            match serde_json::from_str::<Value>(raw_deps) {
                Ok(v) => body["depends_on"] = v,
                Err(e) => return ToolOutcome::err(format!("invalid `depends_on_json`: {e}")),
            }
        }
        let path = format!("/api/repos/{repo_seg}/briefs/launch-group");
        self.proxy_result(self.req_json(Method::POST, &path, Some(&body)).await)
    }

    async fn tool_swarm(&self, action: &str, args: &Value) -> ToolOutcome {
        let repo_id = match self.resolve_repo_id(args).await {
            Ok(id) => id,
            Err(e) => return ToolOutcome::err(e),
        };
        let repo_seg = encode_seg(&repo_id);
        match action {
            "stop" => {
                let path = format!("/api/repos/{repo_seg}/swarm/stop");
                self.proxy_result(self.req_json(Method::POST, &path, None).await)
            }
            "steer" => {
                let Some(message) = opt_str(args, "message") else {
                    return ToolOutcome::err("hub_swarm(steer) requires `message`");
                };
                let path = format!("/api/repos/{repo_seg}/swarm/steer");
                self.proxy_result(
                    self.req_json(Method::POST, &path, Some(&json!({ "message": message })))
                        .await,
                )
            }
            "status" => {
                let run_id = match self.resolve_run_id(&repo_id, args).await {
                    Ok(id) => id,
                    Err(e) => return ToolOutcome::err(e),
                };
                let path = format!(
                    "/api/repos/{repo_seg}/runs/{}/progress",
                    encode_seg(&run_id)
                );
                match self.req_json(Method::GET, &path, None).await {
                    Ok(mut val) => {
                        if let Some(obj) = val.as_object_mut() {
                            obj.insert("run_id".to_owned(), json!(run_id));
                            obj.insert("repo_id".to_owned(), json!(repo_id));
                        }
                        ToolOutcome::ok(val)
                    }
                    Err(e) => ToolOutcome::err(e),
                }
            }
            "board" => {
                let run_id = match self.resolve_run_id(&repo_id, args).await {
                    Ok(id) => id,
                    Err(e) => return ToolOutcome::err(e),
                };
                let path = format!("/runs/{repo_seg}/{}/board", encode_seg(&run_id));
                self.proxy_result(self.req_json(Method::GET, &path, None).await)
            }
            "council_summary" => {
                let run_id = match self.resolve_run_id(&repo_id, args).await {
                    Ok(id) => id,
                    Err(e) => return ToolOutcome::err(e),
                };
                let path = format!("/api/repos/{repo_seg}/runs/{}/council", encode_seg(&run_id));
                self.proxy_result(self.req_json(Method::GET, &path, None).await)
            }
            "jev_receipts" => {
                let run_id = match self.resolve_run_id(&repo_id, args).await {
                    Ok(id) => id,
                    Err(e) => return ToolOutcome::err(e),
                };
                let path = format!("/api/repos/{repo_seg}/runs/{}/jev", encode_seg(&run_id));
                self.proxy_result(self.req_json(Method::GET, &path, None).await)
            }
            other => ToolOutcome::err(format!("unknown hub_swarm action '{other}'")),
        }
    }

    async fn tool_escalations(&self, action: &str, args: &Value) -> ToolOutcome {
        let repo_id = match self.resolve_repo_id(args).await {
            Ok(id) => id,
            Err(e) => return ToolOutcome::err(e),
        };
        let repo_seg = encode_seg(&repo_id);
        match action {
            "list" => {
                let path = format!("/api/repos/{repo_seg}/state");
                match self.req_json(Method::GET, &path, None).await {
                    Ok(state) => {
                        let escalations = state
                            .get("escalations")
                            .cloned()
                            .unwrap_or_else(|| json!([]));
                        ToolOutcome::ok(json!({
                            "repo_id": repo_id,
                            "escalations": escalations,
                        }))
                    }
                    Err(e) => ToolOutcome::err(e),
                }
            }
            "resolve" => {
                let Some(esc_id) = opt_str(args, "escalation_id") else {
                    return ToolOutcome::err("hub_escalations(resolve) requires `escalation_id`");
                };
                let mut body = json!({});
                copy_optional_fields(
                    args,
                    &mut body,
                    &["resolution", "selected_option", "reply", "use_recommended"],
                );
                let path = format!(
                    "/api/repos/{repo_seg}/escalations/{}/resolve",
                    encode_seg(esc_id)
                );
                self.proxy_result(self.req_json(Method::POST, &path, Some(&body)).await)
            }
            other => ToolOutcome::err(format!("unknown hub_escalations action '{other}'")),
        }
    }

    async fn tool_pr_babysit(&self, action: &str, args: &Value) -> ToolOutcome {
        let repo_id = match self.resolve_repo_id(args).await {
            Ok(id) => id,
            Err(e) => return ToolOutcome::err(e),
        };
        let repo_seg = encode_seg(&repo_id);
        let pr_number = args.get("pr_number").and_then(Value::as_u64);
        match action {
            "status" => {
                let path = match pr_number {
                    Some(num) => format!("/api/repos/{repo_seg}/github/pulls/{num}/babysit"),
                    None => format!("/api/repos/{repo_seg}/github/babysit"),
                };
                self.proxy_result(self.req_json(Method::GET, &path, None).await)
            }
            "stop" | "resume" | "merge_now" => {
                let Some(num) = pr_number else {
                    return ToolOutcome::err(format!(
                        "hub_pr_babysit({action}) requires integer `pr_number`"
                    ));
                };
                let suffix = if action == "merge_now" {
                    "merge"
                } else {
                    action
                };
                let path = format!("/api/repos/{repo_seg}/github/pulls/{num}/babysit/{suffix}");
                self.proxy_result(self.req_json(Method::POST, &path, None).await)
            }
            other => ToolOutcome::err(format!("unknown hub_pr_babysit action '{other}'")),
        }
    }

    async fn tool_impact(&self, action: &str, args: &Value) -> ToolOutcome {
        if action != "scan" {
            return ToolOutcome::err(format!("unknown hub_impact action '{action}'"));
        }
        let repo_id = match self.resolve_repo_id(args).await {
            Ok(id) => id,
            Err(e) => return ToolOutcome::err(e),
        };
        let targets = opt_string_vec(args, "targets").unwrap_or_default();
        if targets.is_empty() {
            return ToolOutcome::err("hub_impact(scan) requires non-empty `targets` array");
        }
        let mut body = json!({ "targets": targets });
        if let Some(max_res) = args.get("max_results").and_then(Value::as_u64) {
            body["max_results"] = json!(max_res);
        }
        let path = format!("/api/repos/{}/impact", encode_seg(&repo_id));
        self.proxy_result(self.req_json(Method::POST, &path, Some(&body)).await)
    }

    async fn tool_memory(&self, action: &str, args: &Value) -> ToolOutcome {
        let repo_id = match self.resolve_repo_id(args).await {
            Ok(id) => id,
            Err(e) => return ToolOutcome::err(e),
        };
        let path = format!("/api/repos/{}/memory", encode_seg(&repo_id));
        match action {
            "get" => self.proxy_result(self.req_json(Method::GET, &path, None).await),
            "put" => {
                let Some(scope) = opt_str(args, "scope") else {
                    return ToolOutcome::err("hub_memory(put) requires `scope` ('repo' or 'user')");
                };
                let Some(content) = args.get("content").and_then(Value::as_str) else {
                    return ToolOutcome::err("hub_memory(put) requires `content`");
                };
                self.proxy_result(
                    self.req_json(
                        Method::PUT,
                        &path,
                        Some(&json!({ "scope": scope, "content": content })),
                    )
                    .await,
                )
            }
            other => ToolOutcome::err(format!("unknown hub_memory action '{other}'")),
        }
    }

    async fn tool_blueprints(&self, action: &str, args: &Value) -> ToolOutcome {
        let repo_id = match self.resolve_repo_id(args).await {
            Ok(id) => id,
            Err(e) => return ToolOutcome::err(e),
        };
        let repo_seg = encode_seg(&repo_id);
        let req_bp = || {
            opt_str(args, "blueprint_id")
                .map(encode_seg)
                .ok_or_else(|| format!("hub_blueprints({action}) requires `blueprint_id`"))
        };
        match action {
            "list" => {
                let path = format!("/api/repos/{repo_seg}/blueprints");
                self.proxy_result(self.req_json(Method::GET, &path, None).await)
            }
            "create" => {
                let spec = match parse_spec_json_arg(args, "create") {
                    Ok(v) => v,
                    Err(e) => return ToolOutcome::err(e),
                };
                let path = format!("/api/repos/{repo_seg}/blueprints");
                self.proxy_result(self.req_json(Method::POST, &path, Some(&spec)).await)
            }
            "get" => match req_bp() {
                Ok(bp_seg) => {
                    let path = format!("/api/repos/{repo_seg}/blueprints/{bp_seg}");
                    self.proxy_result(self.req_json(Method::GET, &path, None).await)
                }
                Err(e) => ToolOutcome::err(e),
            },
            "update" => match (req_bp(), parse_spec_json_arg(args, "update")) {
                (Ok(bp_seg), Ok(spec)) => {
                    let path = format!("/api/repos/{repo_seg}/blueprints/{bp_seg}");
                    self.proxy_result(self.req_json(Method::PUT, &path, Some(&spec)).await)
                }
                (Err(e), _) | (_, Err(e)) => ToolOutcome::err(e),
            },
            "challenge" | "dismiss" => match req_bp() {
                Ok(bp_seg) => {
                    let path = format!("/api/repos/{repo_seg}/blueprints/{bp_seg}/{action}");
                    self.proxy_result(self.req_json(Method::POST, &path, None).await)
                }
                Err(e) => ToolOutcome::err(e),
            },
            "address_findings" => match req_bp() {
                Ok(bp_seg) => {
                    let mut body = json!({});
                    copy_optional_fields(args, &mut body, &["feedback"]);
                    let path =
                        format!("/api/repos/{repo_seg}/blueprints/{bp_seg}/address-findings");
                    self.proxy_result(self.req_json(Method::POST, &path, Some(&body)).await)
                }
                Err(e) => ToolOutcome::err(e),
            },
            "lock" => match req_bp() {
                Ok(bp_seg) => {
                    let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
                    let path = format!("/api/repos/{repo_seg}/blueprints/{bp_seg}/lock");
                    self.proxy_result(
                        self.req_json(Method::POST, &path, Some(&json!({ "force": force })))
                            .await,
                    )
                }
                Err(e) => ToolOutcome::err(e),
            },
            "materialize" => match req_bp() {
                Ok(bp_seg) => {
                    let body = json!({
                        "apply_to_disk": args.get("apply_to_disk").and_then(Value::as_bool).unwrap_or(false),
                        "commit_bootstrap": args.get("commit_bootstrap").and_then(Value::as_bool).unwrap_or(false),
                    });
                    let path = format!("/api/repos/{repo_seg}/blueprints/{bp_seg}/materialize");
                    self.proxy_result(self.req_json(Method::POST, &path, Some(&body)).await)
                }
                Err(e) => ToolOutcome::err(e),
            },
            other => ToolOutcome::err(format!("unknown hub_blueprints action '{other}'")),
        }
    }

    async fn resolve_repo_id(&self, args: &Value) -> Result<String, String> {
        if let Some(id) = opt_str(args, "repo_id") {
            return Ok(id.to_owned());
        }
        let Some(candidate) = opt_str(args, "repo_path").or(self.default_repo.as_deref()) else {
            return Err(
                "missing `repo_id` (supply `repo_id`, `repo_path`, or start hub-mcp with `--repo`)"
                    .to_owned(),
            );
        };
        let repos_val = self.req_json(Method::GET, "/api/repos", None).await?;
        find_repo_id_in_list(&repos_val, candidate).ok_or_else(|| {
            format!(
                "repository '{candidate}' is not registered in the Hub; call hub_repos(action: \"register\") first"
            )
        })
    }

    async fn try_resolve_repo_id(&self, args: &Value) -> Option<String> {
        self.resolve_repo_id(args).await.ok()
    }

    async fn resolve_run_id(&self, repo_id: &str, args: &Value) -> Result<String, String> {
        if let Some(run_id) = opt_str(args, "run_id") {
            return Ok(run_id.to_owned());
        }
        let path = format!("/api/repos/{}/state", encode_seg(repo_id));
        let state = self.req_json(Method::GET, &path, None).await?;
        if let Some(active_id) = state
            .pointer("/attention/active_run_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            return Ok(active_id.to_owned());
        }
        if let Some(latest_id) = state
            .pointer("/runs/0/run_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            return Ok(latest_id.to_owned());
        }
        Err(format!(
            "no active or historical run found for repo '{repo_id}'; pass `run_id` explicitly"
        ))
    }

    async fn req_json(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, String> {
        self.req_json_timeout(method, path, body, HTTP_TIMEOUT)
            .await
    }

    async fn req_json_timeout(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<Value, String> {
        let url = format!("{}{path}", self.hub_url);
        let mut req = self.client.request(method, &url).timeout(timeout);
        if let Some(payload) = body {
            req = req.json(payload);
        }
        let resp = req
            .send()
            .await
            .map_err(|err| format!("request to {path} failed: {err}"))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|err| format!("failed reading response from {path}: {err}"))?;
        if !status.is_success() {
            return Err(format!(
                "Hub {path} returned HTTP {}: {text}",
                status.as_u16()
            ));
        }
        if text.trim().is_empty() {
            return Ok(json!({ "ok": true }));
        }
        serde_json::from_str(&text)
            .map_err(|err| format!("Hub {path} returned non-JSON payload: {err}"))
    }

    #[allow(
        clippy::unused_self,
        reason = "keeps tool handlers uniform when converting proxied HTTP responses"
    )]
    fn proxy_result(&self, res: Result<Value, String>) -> ToolOutcome {
        match res {
            Ok(v) => ToolOutcome::ok(v),
            Err(e) => ToolOutcome::err(e),
        }
    }
}

fn find_repo_id_in_list(repos_val: &Value, candidate: &str) -> Option<String> {
    let entries = repos_val.get("repos")?.as_array()?;
    let trimmed = candidate.trim();
    let cand_canon = canonicalize(Path::new(trimmed))
        .ok()
        .map(|p| p.to_string_lossy().into_owned());

    for entry in entries {
        let repo = entry.get("repo").unwrap_or(entry);
        let id = repo.get("id").and_then(Value::as_str)?;
        if id == trimmed {
            return Some(id.to_owned());
        }
    }
    for entry in entries {
        let repo = entry.get("repo").unwrap_or(entry);
        let id = repo.get("id").and_then(Value::as_str)?;
        let Some(repo_path) = repo.get("path").and_then(Value::as_str) else {
            continue;
        };
        if repo_path == trimmed {
            return Some(id.to_owned());
        }
        if let Some(ref cc) = cand_canon {
            if repo_path == cc.as_str() {
                return Some(id.to_owned());
            }
            if let Ok(rp_canon) = canonicalize(Path::new(repo_path))
                && rp_canon.to_string_lossy() == cc.as_str()
            {
                return Some(id.to_owned());
            }
        }
    }
    None
}

fn scrub_value_secret(val: &mut Value, secret: &str) {
    match val {
        Value::String(s) => {
            *s = redact_text_with_secrets(s, &[secret]);
        }
        Value::Array(items) => {
            for item in items {
                scrub_value_secret(item, secret);
            }
        }
        Value::Object(map) => {
            for v in map.values_mut() {
                scrub_value_secret(v, secret);
            }
        }
        _ => {}
    }
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn parse_spec_json_arg(args: &Value, action: &str) -> Result<Value, String> {
    let raw = opt_str(args, "spec_json")
        .ok_or_else(|| format!("hub_blueprints({action}) requires `spec_json`"))?;
    serde_json::from_str(raw).map_err(|e| format!("invalid `spec_json`: {e}"))
}

fn opt_string_vec(args: &Value, key: &str) -> Option<Vec<String>> {
    args.get(key).and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(Value::as_str)
            .map(ToOwned::to_owned)
            .collect()
    })
}

fn copy_optional_fields(src: &Value, dst: &mut Value, keys: &[&str]) {
    let (Some(src_obj), Some(dst_obj)) = (src.as_object(), dst.as_object_mut()) else {
        return;
    };
    for &key in keys {
        if let Some(val) = src_obj.get(key)
            && !val.is_null()
        {
            dst_obj.insert(key.to_owned(), val.clone());
        }
    }
}

fn encode_seg(raw: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0F)]));
        }
    }
    out
}

fn encode_jsonrpc_result(id: &Value, result: &Value) -> String {
    serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    }))
    .unwrap_or_else(|_| {
        r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32603,"message":"serialization error"}}"#
            .to_owned()
    })
}

fn encode_jsonrpc_error(id: &Value, code: i64, message: &str) -> String {
    serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    }))
    .unwrap_or_else(|_| {
        r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32603,"message":"serialization error"}}"#
            .to_owned()
    })
}
