//! PDD Specification for Ticket T3 (`feat-c5-autonomous-hub-mcp`):
//! Autonomous Local Hub Stdio MCP Server (`swarm-runner hub-mcp`) for External Orchestrators.
//!
//! Invariants:
//! - INV-C5-1: Compact 8-tool autonomous surface (`<= 10` tools) with strictly flat JSON schemas
//!   (recursively asserts ZERO `$ref`, `oneOf`, `anyOf`, `allOf`, or nested object unions across
//!   every tool's `inputSchema`, plus seeded `proptest` on `validate_flat_mcp_schema`).
//! - INV-C5-2: `initialize` (`2024-11-05`), `prompts/list`, and `prompts/get("setup_playbook")`
//!   return the interactive onboarding playbook explicitly calling `hub_providers(action: "doctor")`
//!   first and strongly recommending `TypeSafe` Jev (`typesafe/jev-1.14` / `OPENROUTER_API_KEY`)
//!   while noting fail-open skip.
//! - INV-C5-3: Stdio JSON-RPC 2.0 framing emits ZERO stdout output for notifications without `id`
//!   and returns proper `-32700` parse errors on malformed JSON without crashing the stdio loop.
//! - INV-C5-4: Zero-drift live proxy verification against a real in-process `axum` Hub server
//!   (`build_hub_router`) exercising all 8 tools (`hub_repos`, `hub_providers`, `hub_launch`,
//!   `hub_swarm`, `hub_escalations`, `hub_pr_babysit`, `hub_impact`, `hub_memory`).
//! - INV-C5-5: Secret safety invariant — `import_secret` (from local `file_path` AND from a real
//!   process `env_var` via the compiled `swarm-runner hub-mcp` binary), `list_secrets`, error
//!   messages, and `doctor` output NEVER contain raw secret values, while persisting the secret
//!   into the Hub vault.
//! - INV-C5-6: CLI parsing (`swarm-runner hub-mcp --help` + URL precedence) and headless desktop
//!   CLI dispatch (`classify_desktop_launch(&["hub-mcp"]) == DesktopLaunchMode::HeadlessCli`).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "PDD specification test suite"
)]

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

use swarm_runner::adapters::config::{ModelsConfig, save_global_models_config};
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::SwarmHub;
use swarm_runner::adapters::hub_mcp::HubMcpServer;
use swarm_runner::adapters::hub_web::build_hub_router;
use swarm_runner::adapters::secrets::load_secret_env_map;
use swarm_runner::cli::{Cli, Commands};
use swarm_runner::core::desktop::{DesktopLaunchMode, classify_desktop_launch};
use swarm_runner::core::hub_mcp::{
    DEFAULT_HUB_MCP_URL, HUB_MCP_PROTOCOL_VERSION, JsonRpcFrameOutcome, SETUP_PLAYBOOK_PROMPT_NAME,
    hub_mcp_instructions, hub_mcp_prompt_definitions, hub_mcp_tool_definitions,
    parse_jsonrpc_frame, render_setup_playbook_prompt, resolve_hub_mcp_url,
    validate_flat_mcp_schema,
};
use swarm_runner::core::types::ProofTier;

fn fixed_proptest_config() -> ProptestConfig {
    ProptestConfig {
        cases: 128,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_00C5_0001_0001),
        ..ProptestConfig::default()
    }
}

#[derive(Debug, Default)]
struct NoopExecutor;

impl TurnExecutor for NoopExecutor {
    fn execute_turn(&self, _req: TurnRequest) -> BoxTurnFuture<'_> {
        Box::pin(async move {
            Ok(TurnOutcome {
                session_id: None,
                final_text: String::new(),
                quota_exhausted: false,
            })
        })
    }
}

/// Cross-platform hermetic git repo initializer persisting LF line endings in `.git/config`.
fn init_temp_git_repo(dir: &Path) {
    fs::create_dir_all(dir).expect("mkdir repo");
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-q"]);
    run_git(&["config", "core.autocrlf", "false"]);
    run_git(&["config", "core.eol", "lf"]);
    run_git(&["config", "user.email", "c5-spec@local"]);
    run_git(&["config", "user.name", "C5 Spec"]);
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("src/lib.rs"),
        "pub fn ping() -> &'static str { \"pong\" }\n",
    )
    .unwrap();
    run_git(&["add", "-A"]);
    run_git(&["commit", "-q", "-m", "initial"]);
}

fn assert_no_forbidden_schema_keywords(val: &Value, path: &str) {
    match val {
        Value::Object(map) => {
            for forbidden in ["$ref", "oneOf", "anyOf", "allOf"] {
                assert!(
                    !map.contains_key(forbidden),
                    "schema at {path} MUST NOT contain forbidden keyword '{forbidden}': {val}"
                );
            }
            for (k, v) in map {
                assert_no_forbidden_schema_keywords(v, &format!("{path}.{k}"));
            }
        }
        Value::Array(items) => {
            for (idx, item) in items.iter().enumerate() {
                assert_no_forbidden_schema_keywords(item, &format!("{path}[{idx}]"));
            }
        }
        _ => {}
    }
}

async fn call_mcp_json(server: &HubMcpServer, req: Value) -> Value {
    let line = serde_json::to_string(&req).unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(10), server.handle_line(&line))
        .await
        .expect("handle_line must complete within timeout")
        .expect("request with id must produce a JSON-RPC reply");
    serde_json::from_str(&reply).expect("valid JSON-RPC reply")
}

async fn call_tool(
    server: &HubMcpServer,
    id: u64,
    name: &str,
    args: Value,
) -> (bool, Value, String) {
    let resp = call_mcp_json(
        server,
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": args }
        }),
    )
    .await;
    assert!(
        resp.get("error").is_none(),
        "tool {name} returned JSON-RPC error: {resp}"
    );
    let result = &resp["result"];
    let is_error = result["isError"].as_bool().unwrap_or(false);
    let text = result["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let parsed: Value = serde_json::from_str(&text)
        .or_else(|_| {
            result
                .get("structuredContent")
                .cloned()
                .ok_or_else(|| serde_json::Error::io(std::io::Error::other("not json")))
        })
        .unwrap_or_else(|_| json!({ "text": text }));
    (is_error, parsed, text)
}

async fn start_test_hub_server(
    hub: Arc<SwarmHub<NoopExecutor>>,
) -> (String, tokio::task::JoinHandle<()>) {
    let router = build_hub_router(hub);
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback hub port");
    let addr = listener.local_addr().expect("local_addr");
    let base_url = format!("http://{addr}");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (base_url, handle)
}

// =========================================================================
// INV-C5-1: Compact 8-Tool Surface & Strictly Flat JSON Schemas
// =========================================================================

#[test]
fn inv_c5_1_eight_compact_tools_with_strictly_flat_schemas() {
    let tools = hub_mcp_tool_definitions();
    assert!(
        !tools.is_empty() && tools.len() <= 10,
        "compact autonomous surface must have 1..=10 tools, got {}",
        tools.len()
    );
    assert_eq!(
        tools.len(),
        9,
        "expected exactly 9 autonomous Hub MCP tools"
    );

    let names: BTreeSet<&str> = tools
        .iter()
        .map(|t| t["name"].as_str().expect("tool name string"))
        .collect();
    let expected: BTreeSet<&str> = BTreeSet::from([
        "hub_repos",
        "hub_providers",
        "hub_launch",
        "hub_swarm",
        "hub_escalations",
        "hub_pr_babysit",
        "hub_impact",
        "hub_memory",
        "hub_blueprints",
    ]);
    assert_eq!(names, expected, "tool roster mismatch");

    for tool in &tools {
        let name = tool["name"].as_str().unwrap();
        let desc = tool["description"].as_str().unwrap_or("");
        assert!(!desc.trim().is_empty(), "tool {name} must have description");

        let schema = &tool["inputSchema"];
        assert_eq!(
            schema["type"],
            json!("object"),
            "tool {name} inputSchema must be top-level object"
        );
        assert_no_forbidden_schema_keywords(schema, name);
        assert!(
            validate_flat_mcp_schema(schema).is_ok(),
            "tool {name} schema must pass validate_flat_mcp_schema: {schema}"
        );

        let props = schema["properties"]
            .as_object()
            .expect("schema.properties must be object");
        assert!(
            props.contains_key("action"),
            "tool {name} must declare an `action` property"
        );
        let action_enum = props["action"]["enum"]
            .as_array()
            .expect("tool `action` must declare flat string enum");
        assert!(
            !action_enum.is_empty(),
            "tool {name} `action` enum must be non-empty"
        );

        for (prop_name, prop_schema) in props {
            let ty = prop_schema["type"].as_str().unwrap_or_else(|| {
                panic!("tool {name}.{prop_name} must declare scalar/array type")
            });
            match ty {
                "string" | "boolean" | "integer" | "number" => {}
                "array" => {
                    let item_ty = prop_schema["items"]["type"].as_str().unwrap_or("");
                    assert!(
                        matches!(item_ty, "string" | "integer" | "number" | "boolean"),
                        "tool {name}.{prop_name} array items must be flat scalar, got '{item_ty}'"
                    );
                }
                other => {
                    panic!(
                        "tool {name}.{prop_name} must be flat scalar or array-of-scalars, got '{other}'"
                    );
                }
            }
        }

        if let Some(req) = schema.get("required").and_then(Value::as_array) {
            for r in req {
                let r_name = r.as_str().expect("required field name string");
                assert!(
                    props.contains_key(r_name),
                    "tool {name} required field '{r_name}' missing from properties"
                );
            }
        }
    }
}

proptest! {
    #![proptest_config(fixed_proptest_config())]

    #[test]
    fn inv_c5_1_proptest_validate_flat_mcp_schema_rejects_forbidden_constructs(
        kw_idx in 0usize..4,
        prop_name in "[a-z][a-z0-9_]{1,12}",
    ) {
        let forbidden_kw = ["$ref", "oneOf", "anyOf", "allOf"][kw_idx];
        let bad_schema = json!({
            "type": "object",
            "properties": {
                prop_name: { forbidden_kw: [{ "type": "string" }] }
            }
        });
        prop_assert!(
            validate_flat_mcp_schema(&bad_schema).is_err(),
            "validate_flat_mcp_schema must reject '{forbidden_kw}'"
        );

        let nested_obj = json!({
            "type": "object",
            "properties": {
                "nested": { "type": "object", "properties": { "a": { "type": "string" } } }
            }
        });
        prop_assert!(
            validate_flat_mcp_schema(&nested_obj).is_err(),
            "validate_flat_mcp_schema must reject nested object properties"
        );
    }
}

// =========================================================================
// INV-C5-2: `setup_playbook` Prompt & `initialize` Instructions
// =========================================================================

#[test]
fn inv_c5_2_prompts_and_setup_playbook_recommend_doctor_first_and_typesafe_jev() {
    let instructions = hub_mcp_instructions();
    assert!(
        instructions.contains(SETUP_PLAYBOOK_PROMPT_NAME) && instructions.contains("hub_providers"),
        "initialize instructions must guide agent to setup_playbook & hub_providers: {instructions}"
    );

    let prompts = hub_mcp_prompt_definitions();
    let setup = prompts
        .iter()
        .find(|p| p["name"] == SETUP_PLAYBOOK_PROMPT_NAME)
        .expect("prompts/list must expose `setup_playbook`");
    let args = setup["arguments"]
        .as_array()
        .expect("setup_playbook arguments array");
    assert!(
        args.iter().any(|a| a["name"] == "repo_path"),
        "setup_playbook must accept optional `repo_path` argument"
    );

    let rendered = render_setup_playbook_prompt(Some("/workspace/my-app"));
    let text = serde_json::to_string(&rendered).unwrap();
    let lower = text.to_ascii_lowercase();
    assert!(
        text.contains("hub_providers") && lower.contains("doctor"),
        "setup_playbook must instruct running hub_providers(action: \"doctor\") first:\n{text}"
    );
    assert!(
        text.contains("typesafe/jev-1.14") && text.contains("OPENROUTER_API_KEY"),
        "setup_playbook must explicitly recommend TypeSafe Jev (typesafe/jev-1.14 via OPENROUTER_API_KEY):\n{text}"
    );
    assert!(
        lower.contains("import_secret") && lower.contains("fail") && lower.contains("open"),
        "setup_playbook must offer safe import_secret and note fail-open skip:\n{text}"
    );
    assert!(
        text.contains("set_models") && text.contains("hub_repos"),
        "setup_playbook must include model mapping and repo registration steps:\n{text}"
    );
    assert!(
        text.contains("/workspace/my-app"),
        "setup_playbook should interpolate provided repo_path:\n{text}"
    );
}

// =========================================================================
// INV-C5-3: Stdio JSON-RPC 2.0 Framing (Silent Notifications + -32700 Resilience)
// =========================================================================

#[tokio::test]
async fn inv_c5_3_notification_silence_and_malformed_json_parse_error_resilience() {
    // Pure framing checks
    assert_eq!(parse_jsonrpc_frame("   \n"), JsonRpcFrameOutcome::Ignore);
    assert!(matches!(
        parse_jsonrpc_frame("{not valid json"),
        JsonRpcFrameOutcome::ParseError { .. }
    ));
    assert!(matches!(
        parse_jsonrpc_frame(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#),
        JsonRpcFrameOutcome::Notification { .. }
    ));
    assert!(matches!(
        parse_jsonrpc_frame(r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#),
        JsonRpcFrameOutcome::Request { .. }
    ));

    // Live async stdio loop over in-memory buffers
    let server = HubMcpServer::new("http://127.0.0.1:1", None);
    let input = concat!(
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "\n",
        "not-json-at-all\n",
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":3,"method":"prompts/list"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":4,"method":"prompts/get","params":{"name":"setup_playbook"}}"#,
        "\n",
    );
    let reader = tokio::io::BufReader::new(std::io::Cursor::new(input.as_bytes()));
    let mut out_buf: Vec<u8> = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(5),
        server.run_stdio(reader, &mut out_buf),
    )
    .await
    .expect("run_stdio must finish cleanly")
    .expect("run_stdio must not crash on malformed JSON");

    let stdout_str = String::from_utf8(out_buf).expect("valid utf8 stdout");
    let lines: Vec<&str> = stdout_str.lines().collect();
    assert_eq!(
        lines.len(),
        5,
        "expected exactly 5 replies (1 parse error + 4 requests; 0 for blank & notification), got {}:\n{stdout_str}",
        lines.len()
    );

    let parse_err: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(parse_err["error"]["code"], json!(-32700));

    let init_resp: Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(init_resp["id"], json!(1));
    assert_eq!(
        init_resp["result"]["protocolVersion"],
        json!(HUB_MCP_PROTOCOL_VERSION)
    );
    assert!(init_resp["result"]["capabilities"]["tools"].is_object());
    assert!(init_resp["result"]["capabilities"]["prompts"].is_object());
    assert!(
        init_resp["result"]["instructions"]
            .as_str()
            .is_some_and(|s| s.contains(SETUP_PLAYBOOK_PROMPT_NAME)),
        "initialize.result.instructions must mention setup_playbook: {init_resp}"
    );

    let ping_resp: Value = serde_json::from_str(lines[2]).unwrap();
    assert_eq!(ping_resp["id"], json!(2));
    assert!(ping_resp.get("error").is_none());

    let prompts_list: Value = serde_json::from_str(lines[3]).unwrap();
    assert!(
        prompts_list["result"]["prompts"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|p| p["name"] == SETUP_PLAYBOOK_PROMPT_NAME))
    );

    let prompts_get: Value = serde_json::from_str(lines[4]).unwrap();
    assert!(
        serde_json::to_string(&prompts_get["result"])
            .unwrap()
            .contains("typesafe/jev-1.14")
    );
}

// =========================================================================
// INV-C5-4 & INV-C5-5: Live In-Process Hub Proxy & Secret Safety Invariant
// =========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inv_c5_4_and_c5_5_live_hub_proxy_all_8_tools_and_zero_secret_leakage() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("demo-repo");
    init_temp_git_repo(&repo_dir);
    let hub_home = tmp.path().join("hub-home");
    save_global_models_config(&hub_home, &ModelsConfig::default()).unwrap();

    // 0. Unreachable Hub failure path: doctor must still return structured JSON with
    //    hub_reachable=false, ready=false, and non-empty missing_steps.
    let unreachable_mcp = HubMcpServer::new("http://127.0.0.1:1", None);
    let (err, down_doc, _) = call_tool(
        &unreachable_mcp,
        1,
        "hub_providers",
        json!({ "action": "doctor" }),
    )
    .await;
    assert!(
        !err,
        "doctor on unreachable Hub must return structured JSON report, not crash: {down_doc}"
    );
    assert_eq!(down_doc["hub_reachable"], json!(false));
    assert_eq!(down_doc["ready"], json!(false));
    assert!(
        down_doc["missing_steps"]
            .as_array()
            .is_some_and(|arr| !arr.is_empty()),
        "unreachable Hub doctor must populate missing_steps: {down_doc}"
    );

    let hub = Arc::new(SwarmHub::open(hub_home.clone(), Arc::new(NoopExecutor)).expect("open hub"));
    let (hub_url, server_handle) = start_test_hub_server(Arc::clone(&hub)).await;
    let mcp = HubMcpServer::new(hub_url.clone(), None);

    // 1. hub_repos: register -> list -> state -> diff (plus --repo default canonical path context)
    let (err, reg_val, _) = call_tool(
        &mcp,
        10,
        "hub_repos",
        json!({ "action": "register", "repo_path": repo_dir.to_string_lossy() }),
    )
    .await;
    assert!(!err, "hub_repos register failed: {reg_val}");
    let repo_id = reg_val["id"]
        .as_str()
        .expect("register must return repo id")
        .to_owned();

    let (err, list_val, _) = call_tool(&mcp, 11, "hub_repos", json!({ "action": "list" })).await;
    assert!(!err, "hub_repos list failed: {list_val}");
    assert!(
        serde_json::to_string(&list_val).unwrap().contains(&repo_id),
        "hub_repos list must contain registered repo: {list_val}"
    );

    let (err, state_val, _) = call_tool(
        &mcp,
        12,
        "hub_repos",
        json!({ "action": "state", "repo_id": repo_id }),
    )
    .await;
    assert!(!err, "hub_repos state failed: {state_val}");
    let state_raw = serde_json::to_string(&state_val).unwrap();
    assert!(
        state_raw.contains(&repo_id),
        "hub_repos state must return real Hub snapshot naming repo_id: {state_val}"
    );

    let (err, diff_val, _) = call_tool(
        &mcp,
        121,
        "hub_repos",
        json!({ "action": "diff", "repo_id": repo_id }),
    )
    .await;
    assert!(!err, "hub_repos diff failed: {diff_val}");
    assert!(
        diff_val.get("files").is_some_and(Value::is_array)
            || diff_val.get("branch").is_some_and(Value::is_string),
        "hub_repos diff must return real diff snapshot fields: {diff_val}"
    );

    // Default `--repo` context resolution by canonical path (omitting repo_id in tool args).
    let scoped_mcp = HubMcpServer::new(
        hub_url.clone(),
        Some(repo_dir.to_string_lossy().into_owned()),
    );
    let (err, scoped_state, _) =
        call_tool(&scoped_mcp, 122, "hub_repos", json!({ "action": "state" })).await;
    assert!(
        !err,
        "default --repo canonical path context must resolve hub_repos state without repo_id: {scoped_state}"
    );
    assert!(
        serde_json::to_string(&scoped_state)
            .unwrap()
            .contains(&repo_id),
        "default --repo state must resolve to registered repo_id: {scoped_state}"
    );

    // 2. hub_providers: doctor (initially jev_configured == false, flags Jev in recommended_steps)
    let (err, doc1, _) = call_tool(
        &mcp,
        13,
        "hub_providers",
        json!({ "action": "doctor", "repo_id": repo_id }),
    )
    .await;
    assert!(!err, "hub_providers doctor failed: {doc1}");
    assert_eq!(doc1["hub_reachable"], json!(true));
    assert!(doc1["hub_version"].as_str().is_some_and(|v| !v.is_empty()));
    assert!(
        doc1["ready"].is_boolean(),
        "doctor.ready must be boolean: {doc1}"
    );
    assert!(
        doc1["council_ready"].is_boolean(),
        "doctor.council_ready must be boolean: {doc1}"
    );
    assert!(
        doc1["missing_steps"].is_array(),
        "doctor.missing_steps must be array: {doc1}"
    );
    assert_eq!(doc1["target_repo_registered"], json!(true));
    assert_eq!(doc1["jev_configured"], json!(false));
    let rec_str = serde_json::to_string(&doc1["recommended_steps"])
        .unwrap()
        .to_ascii_lowercase();
    assert!(
        rec_str.contains("jev") || rec_str.contains("openrouter"),
        "doctor recommended_steps must flag missing Jev/OpenRouter key: {doc1}"
    );

    // 3. hub_providers: discover & get_models (assert real Hub payloads, not `{}`)
    let (err, disc, _) =
        call_tool(&mcp, 14, "hub_providers", json!({ "action": "discover" })).await;
    assert!(!err, "hub_providers discover failed: {disc}");
    assert!(
        disc.get("providers").is_some_and(Value::is_array) || disc.is_array(),
        "hub_providers discover must return a providers array: {disc}"
    );
    let (err, models, _) = call_tool(
        &mcp,
        15,
        "hub_providers",
        json!({ "action": "get_models", "repo_id": repo_id }),
    )
    .await;
    assert!(!err, "hub_providers get_models failed: {models}");
    assert!(
        models.get("defaults").is_some_and(Value::is_object)
            || models
                .pointer("/effective_config/defaults")
                .is_some_and(Value::is_object),
        "hub_providers get_models must return real defaults config: {models}"
    );

    // 4. Secret safety invariant: import_secret from local file_path (NEVER echoes secret on success OR error!)
    let file_sentinel = "sk-or-v1-C5-FILE-SENTINEL-44556677";
    let secret_file = tmp.path().join("openrouter.key");
    fs::write(&secret_file, format!("{file_sentinel}\n")).unwrap();

    // Error-path non-leakage: invalid secret key name with real sentinel file returns isError=true
    // and MUST NOT echo the raw secret bytes in the error text!
    let (bad_key_err, _, bad_key_raw) = call_tool(
        &mcp,
        159,
        "hub_providers",
        json!({
            "action": "import_secret",
            "key": "bad key!",
            "file_path": secret_file.to_string_lossy()
        }),
    )
    .await;
    assert!(
        bad_key_err,
        "import_secret with invalid key name must return isError=true: {bad_key_raw}"
    );
    assert!(
        !bad_key_raw.contains(file_sentinel),
        "CRITICAL: import_secret error message leaked raw secret: {bad_key_raw}"
    );

    let (err, imp_val, imp_raw) = call_tool(
        &mcp,
        16,
        "hub_providers",
        json!({
            "action": "import_secret",
            "key": "OPENROUTER_API_KEY",
            "file_path": secret_file.to_string_lossy()
        }),
    )
    .await;
    assert!(!err, "import_secret from file_path failed: {imp_val}");
    assert!(
        !imp_raw.contains(file_sentinel),
        "CRITICAL: import_secret response leaked raw secret!"
    );
    assert_eq!(
        load_secret_env_map(&hub_home)
            .get("OPENROUTER_API_KEY")
            .map(String::as_str),
        Some(file_sentinel),
        "import_secret must genuinely persist the secret into Hub vault"
    );

    // Interactive fallback URL when neither file_path nor env_var is supplied
    let (err, url_val, _) = call_tool(
        &mcp,
        17,
        "hub_providers",
        json!({ "action": "import_secret", "key": "GITHUB_TOKEN" }),
    )
    .await;
    assert!(
        !err,
        "interactive import_secret URL fallback failed: {url_val}"
    );
    assert!(
        serde_json::to_string(&url_val)
            .unwrap()
            .contains("/?settings=secrets"),
        "interactive fallback must return local Hub Settings URL: {url_val}"
    );

    // list_secrets & doctor MUST NEVER echo the sentinel value, and doctor now reports jev_configured=true!
    let (err, ls_val, ls_raw) = call_tool(
        &mcp,
        18,
        "hub_providers",
        json!({ "action": "list_secrets" }),
    )
    .await;
    assert!(!err, "list_secrets failed: {ls_val}");
    assert!(ls_raw.contains("OPENROUTER_API_KEY"));
    assert!(
        !ls_raw.contains(file_sentinel),
        "CRITICAL: list_secrets leaked raw secret!"
    );

    let (err, doc2, doc2_raw) = call_tool(
        &mcp,
        19,
        "hub_providers",
        json!({ "action": "doctor", "repo_id": repo_id }),
    )
    .await;
    assert!(!err, "doctor after import failed: {doc2}");
    assert_eq!(doc2["jev_configured"], json!(true));
    assert!(
        !doc2_raw.contains(file_sentinel),
        "CRITICAL: doctor output leaked raw secret!"
    );

    // 5. Real compiled binary `swarm-runner hub-mcp` env_var secret import (non-blocking async +
    //    bounded 30s timeout + kill_on_drop so it never deadlocks or hangs CI!)
    let env_sentinel = "ghp_C5_ENV_SENTINEL_99112233";
    let bin = env!("CARGO_BIN_EXE_swarm-runner");
    let mut child = tokio::process::Command::new(bin)
        .args(["hub-mcp", "--hub-url", &hub_url, "--repo", &repo_id])
        .env("SWARM_TEST_C5_GH_SECRET", env_sentinel)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn compiled swarm-runner hub-mcp");
    {
        let mut stdin = child.stdin.take().unwrap();
        let req = json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "tools/call",
            "params": {
                "name": "hub_providers",
                "arguments": {
                    "action": "import_secret",
                    "key": "GITHUB_TOKEN",
                    "env_var": "SWARM_TEST_C5_GH_SECRET"
                }
            }
        });
        let line = format!("{req}\n");
        stdin.write_all(line.as_bytes()).await.unwrap();
        stdin.shutdown().await.unwrap();
    }
    let output = tokio::time::timeout(Duration::from_secs(30), child.wait_with_output())
        .await
        .expect("compiled swarm-runner hub-mcp must exit within 30s (kill_on_drop cleans up)")
        .expect("wait hub-mcp child");
    let child_stdout = String::from_utf8_lossy(&output.stdout);
    let child_stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "compiled swarm-runner hub-mcp failed:\nstdout: {child_stdout}\nstderr: {child_stderr}"
    );
    assert!(
        !child_stdout.contains(env_sentinel) && !child_stderr.contains(env_sentinel),
        "CRITICAL: compiled hub-mcp leaked env_var secret on stdout/stderr!"
    );
    assert_eq!(
        load_secret_env_map(&hub_home)
            .get("GITHUB_TOKEN")
            .map(String::as_str),
        Some(env_sentinel),
        "env_var import must persist GITHUB_TOKEN into Hub vault"
    );

    // 6. hub_memory: put -> get
    let (err, put_mem, _) = call_tool(
        &mcp,
        20,
        "hub_memory",
        json!({
            "action": "put",
            "repo_id": repo_id,
            "scope": "repo",
            "content": "# Demo Repo Notes\nPrefer pure core helpers.\n"
        }),
    )
    .await;
    assert!(!err, "hub_memory put failed: {put_mem}");
    let (err, get_mem, _) = call_tool(
        &mcp,
        21,
        "hub_memory",
        json!({ "action": "get", "repo_id": repo_id }),
    )
    .await;
    assert!(!err, "hub_memory get failed: {get_mem}");
    assert!(
        serde_json::to_string(&get_mem)
            .unwrap()
            .contains("Prefer pure core helpers")
    );

    // 7. hub_impact: scan (must name `src/lib.rs`)
    let (err, imp_scan, _) = call_tool(
        &mcp,
        22,
        "hub_impact",
        json!({ "action": "scan", "repo_id": repo_id, "targets": ["src/lib.rs"] }),
    )
    .await;
    assert!(!err, "hub_impact scan failed: {imp_scan}");
    assert!(
        serde_json::to_string(&imp_scan)
            .unwrap()
            .contains("src/lib.rs"),
        "hub_impact scan must report target src/lib.rs: {imp_scan}"
    );

    // 8. hub_launch (create_brief + launch_swarm with no_council=true) & hub_swarm
    let (err, brief_val, _) = call_tool(
        &mcp,
        23,
        "hub_launch",
        json!({
            "action": "create_brief",
            "repo_id": repo_id,
            "title": "Autonomous MCP Brief",
            "prompt": "Verify autonomous hub-mcp launch",
            "proof_tier": "standard"
        }),
    )
    .await;
    assert!(!err, "hub_launch create_brief failed: {brief_val}");
    assert!(
        brief_val["id"].as_str().is_some_and(|s| !s.is_empty()),
        "create_brief must return created brief id: {brief_val}"
    );

    let (err, launch_val, _) = call_tool(
        &mcp,
        24,
        "hub_launch",
        json!({
            "action": "launch_swarm",
            "repo_id": repo_id,
            "title": "Direct Autonomous Swarm",
            "prompt": "Run direct autonomous task",
            "proof_tier": "standard",
            "no_council": true
        }),
    )
    .await;
    assert!(!err, "hub_launch launch_swarm failed: {launch_val}");
    let run_id = launch_val["run_id"]
        .as_str()
        .expect("launch_swarm must return run_id")
        .to_owned();
    assert_ne!(run_id, "");

    // Confirm `no_council: true` actually propagated to the launched run's persisted launch plan
    // with C0 ExplicitOverride provenance.
    let active_broker = hub
        .resolve_run_broker(&repo_id, &run_id)
        .expect("launched swarm must be resolvable in Hub");
    let launch_plan = active_broker
        .get_jev_launch_plan()
        .expect("read launch plan")
        .expect("launch_swarm with no_council=true must persist resolved launch plan");
    assert_eq!(
        launch_plan.review_gate,
        swarm_runner::core::jev::ReviewGateMode::SingleCrossFamilyReviewer,
        "no_council=true must force SingleCrossFamilyReviewer on launch plan"
    );
    assert_eq!(
        launch_plan.review_gate_source,
        swarm_runner::core::jev::DecisionSource::ExplicitOverride,
        "no_council=true must record ExplicitOverride provenance"
    );

    let (err, st_val, _) = call_tool(
        &mcp,
        25,
        "hub_swarm",
        json!({ "action": "status", "repo_id": repo_id, "run_id": run_id }),
    )
    .await;
    assert!(!err, "hub_swarm status failed: {st_val}");
    assert!(
        serde_json::to_string(&st_val).unwrap().contains(&run_id),
        "hub_swarm status must echo run_id: {st_val}"
    );

    let (err, cs_val, _) = call_tool(
        &mcp,
        26,
        "hub_swarm",
        json!({ "action": "council_summary", "repo_id": repo_id, "run_id": run_id }),
    )
    .await;
    assert!(!err, "hub_swarm council_summary failed: {cs_val}");
    assert!(
        cs_val.get("council").is_some_and(Value::is_null),
        "council_summary on no-council run must return council: null: {cs_val}"
    );

    let (err, jr_val, _) = call_tool(
        &mcp,
        27,
        "hub_swarm",
        json!({ "action": "jev_receipts", "repo_id": repo_id, "run_id": run_id }),
    )
    .await;
    assert!(!err, "hub_swarm jev_receipts failed: {jr_val}");
    assert!(
        jr_val.get("receipts").is_some_and(Value::is_array) || jr_val.is_array(),
        "hub_swarm jev_receipts must return a receipts array: {jr_val}"
    );

    // 9. hub_escalations: list
    let (err, esc_val, _) = call_tool(
        &mcp,
        28,
        "hub_escalations",
        json!({ "action": "list", "repo_id": repo_id }),
    )
    .await;
    assert!(!err, "hub_escalations list failed: {esc_val}");
    assert!(
        esc_val.get("escalations").is_some_and(Value::is_array) || esc_val.is_array(),
        "hub_escalations list must return an escalations array: {esc_val}"
    );

    // 10. hub_pr_babysit: status
    let (err, pb_val, _) = call_tool(
        &mcp,
        29,
        "hub_pr_babysit",
        json!({ "action": "status", "repo_id": repo_id }),
    )
    .await;
    assert!(!err, "hub_pr_babysit status failed: {pb_val}");
    assert!(
        pb_val.get("babysitters").is_some_and(Value::is_array) || pb_val.is_array(),
        "hub_pr_babysit status must return a babysitters array: {pb_val}"
    );

    // Cleanly stop active swarm & shut down in-process Hub
    let (err, stop_val, _) = call_tool(
        &mcp,
        30,
        "hub_swarm",
        json!({ "action": "stop", "repo_id": repo_id }),
    )
    .await;
    assert!(!err, "hub_swarm stop failed: {stop_val}");
    let _ = ProofTier::Standard;
    server_handle.abort();
}

// =========================================================================
// INV-C5-6: CLI Dispatch, URL Precedence, and Headless Desktop Registration
// =========================================================================

#[test]
fn inv_c5_6_cli_help_url_precedence_and_desktop_headless_dispatch() {
    assert_eq!(
        resolve_hub_mcp_url(None, None),
        DEFAULT_HUB_MCP_URL,
        "default URL must be http://127.0.0.1:7742"
    );
    assert_eq!(
        resolve_hub_mcp_url(None, Some("http://127.0.0.1:8888/")),
        "http://127.0.0.1:8888",
        "SWARM_HUB_URL env var must override default and strip trailing slash"
    );
    assert_eq!(
        resolve_hub_mcp_url(
            Some("http://127.0.0.1:9999/"),
            Some("http://127.0.0.1:8888")
        ),
        "http://127.0.0.1:9999",
        "--hub-url CLI flag must override SWARM_HUB_URL"
    );

    let parsed = Cli::try_parse_from([
        "swarm-runner",
        "hub-mcp",
        "--hub-url",
        "http://127.0.0.1:8899",
        "--repo",
        "/tmp/my-repo",
    ])
    .expect("Cli::try_parse_from hub-mcp");
    match parsed.command {
        Commands::HubMcp { hub_url, repo } => {
            assert_eq!(hub_url.as_deref(), Some("http://127.0.0.1:8899"));
            assert_eq!(repo.as_deref(), Some("/tmp/my-repo"));
        }
        other => panic!("expected Commands::HubMcp, got {other:?}"),
    }

    // Compiled binary `swarm-runner hub-mcp --help` exits 0 cleanly.
    let help_out = Command::new(env!("CARGO_BIN_EXE_swarm-runner"))
        .args(["hub-mcp", "--help"])
        .output()
        .expect("run swarm-runner hub-mcp --help");
    assert!(
        help_out.status.success(),
        "swarm-runner hub-mcp --help failed: {}",
        String::from_utf8_lossy(&help_out.stderr)
    );
    let help_text = String::from_utf8_lossy(&help_out.stdout);
    assert!(
        help_text.contains("--hub-url") && help_text.contains("--repo"),
        "hub-mcp --help must document --hub-url and --repo:\n{help_text}"
    );

    // Desktop bundle headless CLI dispatch MUST recognize "hub-mcp".
    assert_eq!(
        classify_desktop_launch(&["hub-mcp".to_owned()]),
        DesktopLaunchMode::HeadlessCli,
        "`hub-mcp` must be registered in classify_desktop_launch for headless desktop dispatch"
    );
}
