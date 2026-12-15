//! `hub-mcp` Blueprint & greenfield repo-create proxy handlers (`hub_repos(create)` and
//! `hub_blueprints`).

use reqwest::Method;
use serde_json::{Value, json};

use super::{HubMcpServer, ToolOutcome, copy_optional_fields, encode_seg, opt_str};

impl HubMcpServer {
    pub(super) async fn tool_repos(&self, action: &str, args: &Value) -> ToolOutcome {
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
            "remove" => match self.resolve_repo_id(args).await {
                Ok(id) => {
                    let path = format!("/api/repos/{}", encode_seg(&id));
                    self.proxy_result(self.req_json(Method::DELETE, &path, None).await)
                }
                Err(e) => ToolOutcome::err(e),
            },
            "state" | "diff" => match self.resolve_repo_id(args).await {
                Ok(id) => {
                    let path = format!("/api/repos/{}/{action}", encode_seg(&id));
                    self.proxy_result(self.req_json(Method::GET, &path, None).await)
                }
                Err(e) => ToolOutcome::err(e),
            },
            other => ToolOutcome::err(format!("unknown hub_repos action '{other}'")),
        }
    }

    pub(super) async fn tool_blueprints(&self, action: &str, args: &Value) -> ToolOutcome {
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
            "create" => match parse_spec_json_arg(args, "create") {
                Ok(spec) => {
                    let path = format!("/api/repos/{repo_seg}/blueprints");
                    self.proxy_result(self.req_json(Method::POST, &path, Some(&spec)).await)
                }
                Err(e) => ToolOutcome::err(e),
            },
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
}

fn parse_spec_json_arg(args: &Value, action: &str) -> Result<Value, String> {
    let raw = opt_str(args, "spec_json")
        .ok_or_else(|| format!("hub_blueprints({action}) requires `spec_json`"))?;
    serde_json::from_str(raw).map_err(|e| format!("invalid `spec_json`: {e}"))
}
