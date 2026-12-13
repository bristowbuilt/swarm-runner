#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "integration tests use expect/unwrap for explicit failure diagnostics"
)]

use std::collections::BTreeMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use tempfile::TempDir;
use tower::ServiceExt;

use swarm_runner::adapters::drivers::claude_cli::ClaudeCliDriver;
use swarm_runner::adapters::drivers::codex_cli::build_codex_exec_args;
use swarm_runner::adapters::drivers::pi_rpc::build_pi_rpc_args;
use swarm_runner::adapters::drivers::{MultiDriverExecutor, TurnRequest};
use swarm_runner::adapters::hub::SwarmHub;
use swarm_runner::adapters::hub_web::{PeerIpOverride, build_hub_router};
use swarm_runner::core::providers::{
    DiscoveredProvider, FailoverConfig, ModelsConfig, ProviderCatalog, ProviderId, RoleModelTarget,
    recommend_models_config,
};
use swarm_runner::core::reasoning::ReasoningEffort;
use swarm_runner::core::types::{MemberName, RoleId};

#[test]
fn reasoning_effort_serde_alias_and_smart_defaults() {
    // Supports both `reasoning_effort` and `effort` alias in TOML.
    let toml_raw = r#"
[defaults]
driver = "acp"
provider = "antigravity"
model = "neon"

[roles.coordinator]
driver = "claude"
provider = "claude"
model = "sonnet"
effort = "low"

[roles.reviewer]
driver = "claude"
provider = "claude"
model = "opus"
reasoning_effort = "xhigh"
"#;
    let parsed: ModelsConfig = toml::from_str(toml_raw).expect("parse models.toml");
    assert_eq!(
        parsed.effective_reasoning_effort(RoleId::Coordinator),
        ReasoningEffort::Low
    );
    assert_eq!(
        parsed.effective_reasoning_effort(RoleId::Reviewer),
        ReasoningEffort::Xhigh
    );
    // Unconfigured roles use smart per-role defaults.
    assert_eq!(
        parsed.effective_reasoning_effort(RoleId::Mechanic),
        ReasoningEffort::Low
    );
    assert_eq!(
        parsed.effective_reasoning_effort(RoleId::VisualCritic),
        ReasoningEffort::Medium
    );
    assert_eq!(
        parsed.effective_reasoning_effort(RoleId::SpecAuthor),
        ReasoningEffort::High
    );
    assert_eq!(
        parsed.effective_reasoning_effort(RoleId::Builder),
        ReasoningEffort::High
    );

    // `recommend_models_config` populates smart per-role reasoning effort defaults.
    let catalog = ProviderCatalog::from_providers(vec![
        DiscoveredProvider {
            id: ProviderId::Antigravity,
            label: "Antigravity".to_owned(),
            driver: "acp".to_owned(),
            installed: true,
            ready: true,
            detail: "ready".to_owned(),
            models: Vec::new(),
            accounts: Vec::new(),
        },
        DiscoveredProvider {
            id: ProviderId::Claude,
            label: "Claude".to_owned(),
            driver: "claude".to_owned(),
            installed: true,
            ready: true,
            detail: "ready".to_owned(),
            models: Vec::new(),
            accounts: Vec::new(),
        },
    ]);
    let rec = recommend_models_config(&catalog);
    assert_eq!(
        rec.effective_reasoning_effort(RoleId::Coordinator),
        ReasoningEffort::Low
    );
    assert_eq!(
        rec.effective_reasoning_effort(RoleId::Mechanic),
        ReasoningEffort::Low
    );
    assert_eq!(
        rec.effective_reasoning_effort(RoleId::VisualCritic),
        ReasoningEffort::Medium
    );
    assert_eq!(
        rec.effective_reasoning_effort(RoleId::SpecAuthor),
        ReasoningEffort::High
    );
    assert_eq!(
        rec.effective_reasoning_effort(RoleId::Reviewer),
        ReasoningEffort::High
    );
}

#[cfg(unix)]
#[tokio::test]
async fn reasoning_effort_wired_to_claude_codex_and_pi_drivers() {
    let tmp = TempDir::new().expect("tempdir");
    let run_dir = tmp.path().join("run");
    fs::create_dir_all(&run_dir).expect("mkdir run");

    let base_req = |driver: &str, effort: Option<ReasoningEffort>| TurnRequest {
        member: MemberName::parse_any("worker-1").expect("member"),
        role: RoleId::Reviewer,
        driver: driver.to_owned(),
        model: "gpt-5.4".to_owned(),
        acp_command: Vec::new(),
        billing: None,
        cwd: tmp.path().to_path_buf(),
        run_dir: run_dir.clone(),
        system_prompt: String::new(),
        user_message: "check".to_owned(),
        attachments: Vec::new(),
        mcp_url: String::new(),
        mcp_token: String::new(),
        resume_session_id: None,
        fork_session: false,
        read_only: false,
        keep_warm: false,
        reasoning_effort: effort,
        activity_tx: None,
    };

    // 1. Codex CLI args include `-c model_reasoning_effort="xhigh"`.
    let codex_args = build_codex_exec_args(&base_req("codex", Some(ReasoningEffort::Xhigh)), None);
    assert!(
        codex_args
            .iter()
            .any(|a| a == "model_reasoning_effort=\"xhigh\""),
        "codex args missing reasoning effort: {codex_args:?}"
    );

    // 2. Pi RPC args include `--thinking low`.
    let pi_args = build_pi_rpc_args(&base_req("pi", Some(ReasoningEffort::Low)), None);
    let thinking_pos = pi_args
        .iter()
        .position(|a| a == "--thinking")
        .expect("--thinking flag");
    assert_eq!(
        pi_args.get(thinking_pos + 1).map(String::as_str),
        Some("low")
    );

    // 3. Claude CLI receives `--effort max` for Xhigh (`--effort low` for Low).
    let argv_log = tmp.path().join("claude_argv.txt");
    let claude_shim = format!(
        "printf '%s\n' \"$@\" > \"{}\"\nprintf '{{\"type\":\"result\",\"session_id\":\"c1\",\"result\":\"ok\"}}\\n'\n",
        argv_log.display()
    );
    let mut claude_req = base_req("claude", Some(ReasoningEffort::Xhigh));
    claude_req.acp_command = vec![
        "sh".to_owned(),
        "-c".to_owned(),
        claude_shim,
        "claude".to_owned(),
    ];
    let out = ClaudeCliDriver::with_hub_home(tmp.path().join("hub"))
        .run_turn(claude_req)
        .await
        .expect("claude run_turn");
    assert_eq!(out.final_text, "ok");
    let argv = fs::read_to_string(&argv_log).expect("read argv log");
    assert!(
        argv.contains("--effort\nmax\n"),
        "expected `--effort max` for Claude Xhigh, got:\n{argv}"
    );
}

#[tokio::test]
async fn hub_settings_api_and_ui_expose_per_role_reasoning_effort() {
    let tmp = TempDir::new().expect("tempdir");
    let hub = Arc::new(
        SwarmHub::open(
            tmp.path().join("hub-home"),
            Arc::new(MultiDriverExecutor::new()),
        )
        .expect("open hub"),
    );
    let router = build_hub_router(hub);

    // 1. PUT /api/settings/models persists per-role reasoning_effort and GET returns it.
    let cfg = ModelsConfig {
        defaults: RoleModelTarget {
            driver: "acp".to_owned(),
            provider: "antigravity".to_owned(),
            model: "neon".to_owned(),
            command: Vec::new(),
            reasoning_effort: Some(ReasoningEffort::High),
            billing: None,
            fallbacks: Vec::new(),
        },
        roles: BTreeMap::from([
            (
                "coordinator".to_owned(),
                RoleModelTarget {
                    driver: "claude".to_owned(),
                    provider: "claude".to_owned(),
                    model: "sonnet".to_owned(),
                    command: Vec::new(),
                    reasoning_effort: Some(ReasoningEffort::Low),
                    billing: None,
                    fallbacks: Vec::new(),
                },
            ),
            (
                "reviewer".to_owned(),
                RoleModelTarget {
                    driver: "claude".to_owned(),
                    provider: "claude".to_owned(),
                    model: "opus".to_owned(),
                    command: Vec::new(),
                    reasoning_effort: Some(ReasoningEffort::Xhigh),
                    billing: None,
                    fallbacks: Vec::new(),
                },
            ),
        ]),
        failover: FailoverConfig {
            chain: vec!["neon".to_owned()],
        },
        tools: std::collections::BTreeMap::new(),
        council: swarm_runner::core::council::CouncilConfig::default(),
    };

    let mut put_req = Request::builder()
        .method("PUT")
        .uri("/api/settings/models")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&cfg).expect("encode")))
        .expect("build PUT");
    put_req
        .extensions_mut()
        .insert(PeerIpOverride(IpAddr::V4(Ipv4Addr::LOCALHOST)));
    let put_resp = router.clone().oneshot(put_req).await.expect("PUT resp");
    assert_eq!(put_resp.status(), StatusCode::OK);

    let mut get_req = Request::builder()
        .method("GET")
        .uri("/api/settings/models")
        .body(Body::empty())
        .expect("build GET");
    get_req
        .extensions_mut()
        .insert(PeerIpOverride(IpAddr::V4(Ipv4Addr::LOCALHOST)));
    let get_resp = router.clone().oneshot(get_req).await.expect("GET resp");
    assert_eq!(get_resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(get_resp.into_body(), 1024 * 1024)
        .await
        .expect("read body");
    let json_val: serde_json::Value = serde_json::from_slice(&body).expect("parse json");
    assert_eq!(
        json_val.pointer("/global_config/roles/coordinator/reasoning_effort"),
        Some(&serde_json::json!("low"))
    );
    assert_eq!(
        json_val.pointer("/global_config/roles/reviewer/reasoning_effort"),
        Some(&serde_json::json!("xhigh"))
    );
}
