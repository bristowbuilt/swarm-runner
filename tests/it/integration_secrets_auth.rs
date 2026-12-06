//! Integration proof suite for Ticket T2: 0o600 Local Secrets Vault, Hub Secrets
//! & 1-Click OAuth Login APIs, Multi-Driver Env Injection (with Antigravity OAuth
//! isolation), and Secret Redaction.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "integration proof assertions use expect/unwrap for explicit failure diagnostics"
)]

use crate::isolated;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use serde_json::{Value, json};
use tempfile::TempDir;

use swarm_runner::adapters::drivers::acp::AcpDriver;
use swarm_runner::adapters::drivers::claude_cli::ClaudeCliDriver;
use swarm_runner::adapters::drivers::codex_cli::CodexCliDriver;
use swarm_runner::adapters::drivers::pi_rpc::PiRpcDriver;
use swarm_runner::adapters::drivers::{
    BoxTurnFuture, MultiDriverExecutor, TurnExecutor, TurnOutcome, TurnRequest,
};
use swarm_runner::adapters::hub::{ProviderSmokeTestRequest, SwarmHub};
use swarm_runner::adapters::hub_web::build_hub_router;
use swarm_runner::adapters::provider::ProviderError;
use swarm_runner::adapters::secrets::{
    extract_device_code, extract_oauth_url, secrets_vault_path, set_secret,
};
use swarm_runner::core::types::{MemberName, RoleId};

#[derive(Debug, Default)]
struct LeakingMockExecutor {
    secret_to_leak: Option<String>,
}

impl TurnExecutor for LeakingMockExecutor {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        let leak = self.secret_to_leak.clone();
        Box::pin(async move {
            if let Some(secret) = leak {
                return Err(ProviderError::Transport {
                    member: req.member.to_string(),
                    reason: format!("upstream rejected Bearer {secret} with HTTP 401"),
                });
            }
            Ok(TurnOutcome {
                session_id: Some("mock-sess".to_owned()),
                final_text: "OK".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

struct TestHub {
    _tmp: TempDir,
    hub_home: PathBuf,
    repo_dir: PathBuf,
    hub: Arc<SwarmHub<LeakingMockExecutor>>,
    base_url: String,
    client: reqwest::Client,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for TestHub {
    fn drop(&mut self) {
        self.hub.shutdown_all_swarms();
        self.server.abort();
    }
}

impl TestHub {
    async fn start(executor: LeakingMockExecutor) -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let hub_home = tmp.path().join("hub-home");
        let repo_dir = tmp.path().join("sample-repo");
        fs::create_dir_all(&repo_dir).expect("mkdir repo");
        init_temp_git_repo(&repo_dir);

        let hub = Arc::new(SwarmHub::open(hub_home.clone(), Arc::new(executor)).expect("open hub"));
        let app = build_hub_router(Arc::clone(&hub));
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let base_url = format!("http://{addr}");
        hub.set_base_url(base_url.clone());

        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        Self {
            _tmp: tmp,
            hub_home,
            repo_dir,
            hub,
            base_url,
            client: reqwest::Client::new(),
            server,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }
}

fn init_temp_git_repo(dir: &Path) {
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "t2@test.local"][..],
        &["config", "user.name", "T2 Test"][..],
    ] {
        let st = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git init");
        assert!(st.success());
    }
    fs::write(dir.join("README.md"), "# t2 repo\n").expect("write README");
    assert!(
        Command::new("git")
            .args(["add", "."])
            .current_dir(dir)
            .status()
            .expect("git add")
            .success()
    );
    assert!(
        Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(dir)
            .status()
            .expect("git commit")
            .success()
    );
}

#[tokio::test]
async fn secrets_vault_0600_http_crud_zero_leak_and_no_repo_files() {
    let h = TestHub::start(LeakingMockExecutor::default()).await;
    let _repo = h.hub.register_repo(&h.repo_dir).expect("register repo");

    // 1. Fresh GET /api/settings/secrets returns all 5 canonical keys unconfigured.
    let initial_resp = h
        .client
        .get(h.url("/api/settings/secrets"))
        .send()
        .await
        .expect("GET /api/settings/secrets");
    assert_eq!(initial_resp.status(), 200);
    let initial: Value = initial_resp.json().await.expect("parse initial secrets");
    let items = initial["secrets"].as_array().expect("secrets array");
    let keys: Vec<&str> = items.iter().filter_map(|v| v["key"].as_str()).collect();
    assert_eq!(
        keys,
        vec![
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "GEMINI_API_KEY",
            "OPENROUTER_API_KEY",
            "DEEPSEEK_API_KEY",
        ]
    );
    for item in items {
        assert_eq!(item["configured"], json!(false));
        assert_eq!(item["masked_hint"], Value::Null);
        assert_eq!(item["updated_at_utc"], Value::Null);
    }

    // 2. PUT /api/settings/secrets persists atomically with 0o600 and NEVER echoes raw value.
    let raw_anthropic = "sk-ant-api03-ULTRA_SECRET_TOKEN_VALUE_4242";
    let put_resp = h
        .client
        .put(h.url("/api/settings/secrets"))
        .json(&json!({
            "key": "ANTHROPIC_API_KEY",
            "value": raw_anthropic
        }))
        .send()
        .await
        .expect("PUT /api/settings/secrets");
    assert_eq!(put_resp.status(), 200);
    let put_text = put_resp.text().await.expect("PUT body text");
    assert!(
        !put_text.contains(raw_anthropic),
        "PUT response must NEVER echo raw secret value: {put_text}"
    );
    let put_json: Value = serde_json::from_str(&put_text).expect("parse PUT json");
    assert_eq!(put_json["saved"], json!(true));
    assert_eq!(put_json["summary"]["key"], json!("ANTHROPIC_API_KEY"));
    assert_eq!(put_json["summary"]["configured"], json!(true));
    assert_eq!(put_json["summary"]["masked_hint"], json!("sk-...4242"));
    assert!(put_json["summary"]["updated_at_utc"].as_str().is_some());

    // Save a custom secret too.
    let raw_custom = "custom-secret-token-9999";
    let put_custom = h
        .client
        .put(h.url("/api/settings/secrets"))
        .json(&json!({
            "key": "CUSTOM_T2_KEY",
            "value": raw_custom
        }))
        .send()
        .await
        .expect("PUT custom secret");
    assert_eq!(put_custom.status(), 200);
    let put_custom_text = put_custom.text().await.expect("custom PUT text");
    assert!(!put_custom_text.contains(raw_custom));

    // Verify `<hub_home>/secrets.json` exists with exact 0o600 permissions, zero `.tmp` files,
    // and ZERO secret files inside the registered git repo.
    let vault_path = secrets_vault_path(&h.hub_home);
    assert!(vault_path.is_file(), "secrets.json must exist in hub_home");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&vault_path)
            .expect("vault metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o600,
            "secrets.json must enforce 0o600 permissions, got {mode:o}"
        );
    }
    for entry in fs::read_dir(&h.hub_home).expect("read hub_home") {
        let name = entry.expect("dir entry").file_name();
        assert!(
            !name.to_string_lossy().ends_with(".tmp"),
            "atomic write left temporary file in hub_home: {}",
            name.to_string_lossy()
        );
    }
    assert!(!h.repo_dir.join("secrets.json").exists());
    assert!(!h.repo_dir.join(".swarm/secrets.json").exists());

    // 3. Subsequent GET never contains raw secrets and lists custom key after canonical keys.
    let get_resp = h
        .client
        .get(h.url("/api/settings/secrets"))
        .send()
        .await
        .expect("GET after PUT");
    assert_eq!(get_resp.status(), 200);
    let get_text = get_resp.text().await.expect("GET body");
    assert!(!get_text.contains(raw_anthropic));
    assert!(!get_text.contains(raw_custom));
    let get_json: Value = serde_json::from_str(&get_text).expect("parse GET json");
    let after_items = get_json["secrets"].as_array().expect("after secrets");
    assert_eq!(after_items.len(), 6);
    assert_eq!(after_items[0]["key"], json!("ANTHROPIC_API_KEY"));
    assert_eq!(after_items[0]["configured"], json!(true));
    assert_eq!(after_items[0]["masked_hint"], json!("sk-...4242"));
    assert_eq!(after_items[5]["key"], json!("CUSTOM_T2_KEY"));
    assert_eq!(after_items[5]["configured"], json!(true));

    // 4. Invalid / reserved keys and control-byte values return 400 without echoing secret.
    let poison_secret = "sk-bad-secret-value\ninjected-line";
    for bad in [
        json!({ "key": "PATH", "value": "sk-valid-1234567890" }),
        json!({ "key": "DYLD_INSERT_LIBRARIES", "value": "sk-valid-1234567890" }),
        json!({ "key": "LD_PRELOAD", "value": "sk-valid-1234567890" }),
        json!({ "key": "lowercase_key", "value": "sk-valid-1234567890" }),
        json!({ "key": "OPENAI_API_KEY", "value": "   " }),
        json!({ "key": "OPENAI_API_KEY", "value": poison_secret }),
    ] {
        let resp = h
            .client
            .put(h.url("/api/settings/secrets"))
            .json(&bad)
            .send()
            .await
            .expect("PUT bad secret");
        assert_eq!(resp.status(), 400, "expected 400 for {bad}");
        let err_body = resp.text().await.expect("err body");
        assert!(
            !err_body.contains("sk-bad-secret-value"),
            "error body leaked raw secret: {err_body}"
        );
    }

    // 5. DELETE /api/settings/secrets/{key} removes secret cleanly and rejects reserved keys.
    let bad_del = h
        .client
        .delete(h.url("/api/settings/secrets/PATH"))
        .send()
        .await
        .expect("DELETE reserved");
    assert_eq!(bad_del.status(), 400);

    let del_resp = h
        .client
        .delete(h.url("/api/settings/secrets/ANTHROPIC_API_KEY"))
        .send()
        .await
        .expect("DELETE ANTHROPIC_API_KEY");
    assert_eq!(del_resp.status(), 200);
    let del_json: Value = del_resp.json().await.expect("DELETE json");
    assert_eq!(del_json["deleted"], json!(true));
    assert_eq!(del_json["key"], json!("ANTHROPIC_API_KEY"));

    let post_del: Value = h
        .client
        .get(h.url("/api/settings/secrets"))
        .send()
        .await
        .expect("GET after DELETE")
        .json()
        .await
        .expect("post_del json");
    assert_eq!(post_del["secrets"][0]["key"], json!("ANTHROPIC_API_KEY"));
    assert_eq!(post_del["secrets"][0]["configured"], json!(false));
    assert_eq!(post_del["secrets"][0]["masked_hint"], Value::Null);
}

#[tokio::test]
async fn smoke_test_error_scrubs_vault_secrets_before_returning_http_response() {
    let secret = "sk-leak-proof-secret-token-8888";
    let h = TestHub::start(LeakingMockExecutor {
        secret_to_leak: Some(secret.to_owned()),
    })
    .await;
    set_secret(&h.hub_home, "OPENAI_API_KEY", secret).expect("store secret");

    let resp = h
        .client
        .post(h.url("/api/providers/test"))
        .json(&json!({
            "driver": "codex",
            "provider": "codex",
            "model": "gpt-5",
            "command": []
        }))
        .send()
        .await
        .expect("POST /api/providers/test");
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.expect("smoke test body");
    assert!(
        !body.contains(secret),
        "smoke test error response leaked raw vault secret: {body}"
    );
    assert!(
        body.contains("[REDACTED]"),
        "expected [REDACTED] placeholder in scrubbed error: {body}"
    );
}

#[tokio::test]
async fn provider_login_endpoint_rejects_unknown_and_unsupported_providers() {
    let h = TestHub::start(LeakingMockExecutor::default()).await;

    let unknown = h
        .client
        .post(h.url("/api/providers/totally-unknown-provider/login"))
        .send()
        .await
        .expect("POST unknown provider login");
    assert_eq!(
        unknown.status(),
        404,
        "unknown provider login must return 404"
    );

    for non_oauth in ["pi", "opencode"] {
        let resp = h
            .client
            .post(h.url(&format!("/api/providers/{non_oauth}/login")))
            .send()
            .await
            .expect("POST non-oauth login");
        assert_eq!(
            resp.status(),
            400,
            "non-OAuth provider '{non_oauth}' login must return 400"
        );
    }

    // Verify OAuth URL & device code extraction helpers directly.
    let cli_output = "\x1b[36mVisit:\x1b[0m https://accounts.example.com/oauth/device\nEnter verification code: ABCD-7788\n";
    assert_eq!(
        extract_oauth_url(cli_output).as_deref(),
        Some("https://accounts.example.com/oauth/device")
    );
    assert_eq!(
        extract_device_code(cli_output).as_deref(),
        Some("ABCD-7788")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn driver_env_injection_reaches_all_drivers_and_preserves_antigravity_isolation() {
    use std::os::unix::fs::PermissionsExt;

    if !isolated::rerun(
        "integration_secrets_auth::driver_env_injection_reaches_all_drivers_and_preserves_antigravity_isolation",
    ) {
        return;
    }

    let tmp = TempDir::new().expect("tempdir");
    let hub_home = tmp.path().join("vault-home");
    let run_dir = tmp.path().join("run");
    fs::create_dir_all(&run_dir).expect("mkdir run_dir");

    let custom_key = "SWARM_T2_VAULT_PROBE_KEY";
    let custom_val = "vault-secret-value-t2-9999";
    let gemini_val = "AIzaSyT2VaultGeminiKey123456";
    set_secret(&hub_home, custom_key, custom_val).expect("set custom key");
    set_secret(&hub_home, "GEMINI_API_KEY", gemini_val).expect("set GEMINI_API_KEY");

    let base_req = |driver: &str, cmd: Vec<String>| TurnRequest {
        member: MemberName::coordinator(),
        role: RoleId::Coordinator,
        driver: driver.to_owned(),
        model: String::new(),
        acp_command: cmd,
        billing: None,
        cwd: tmp.path().to_path_buf(),
        run_dir: run_dir.clone(),
        system_prompt: String::new(),
        user_message: "check env".to_owned(),
        attachments: Vec::new(),
        mcp_url: String::new(),
        mcp_token: String::new(),
        resume_session_id: None,
        fork_session: false,
        read_only: true,
        keep_warm: false,
        reasoning_effort: None,
        activity_tx: None,
    };
    // 1. Third-party ACP server (not Antigravity) MUST receive BOTH custom vault key AND GEMINI_API_KEY.
    let acp_script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"authMethods":[]}}\n'
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":3,"result":{"sessionId":"acp-env-1"}}\n'
      ;;
    *'"method":"session/prompt"'*)
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"custom=%s gemini=%s"}}}}\n' "${SWARM_T2_VAULT_PROBE_KEY:-MISSING}" "${GEMINI_API_KEY:-MISSING}"
      printf '{"jsonrpc":"2.0","id":5,"result":{"stopReason":"end_turn"}}\n'
      exit 0
      ;;
  esac
done
"#;
    let third_party_out = AcpDriver::with_hub_home(hub_home.clone())
        .run_turn(base_req(
            "acp",
            vec!["sh".to_owned(), "-c".to_owned(), acp_script.to_owned()],
        ))
        .await
        .expect("third-party ACP turn");
    assert!(
        third_party_out
            .final_text
            .contains(&format!("custom={custom_val}")),
        "third-party ACP missing vault key: {}",
        third_party_out.final_text
    );
    assert!(
        third_party_out.final_text.contains("gemini=")
            && !third_party_out.final_text.contains("gemini=MISSING"),
        "third-party ACP must NOT strip GEMINI_API_KEY: {}",
        third_party_out.final_text
    );

    // 2. Antigravity ACP server (executable basename `antigravity-acp`) MUST strip GEMINI_API_KEY
    //    even when stored in `<hub_home>/secrets.json` so OAuth isolation stays intact.
    let mock_agy_path = tmp.path().join("antigravity-acp");
    fs::write(&mock_agy_path, format!("#!/bin/sh\n{acp_script}")).expect("write mock antigravity");
    fs::set_permissions(&mock_agy_path, fs::Permissions::from_mode(0o755))
        .expect("chmod mock antigravity");
    let agy_out = AcpDriver::with_hub_home(hub_home.clone())
        .run_turn(base_req(
            "acp",
            vec![mock_agy_path.to_string_lossy().into_owned()],
        ))
        .await
        .expect("antigravity ACP turn");
    assert!(
        agy_out.final_text.contains("gemini=MISSING"),
        "Antigravity ACP MUST strip GEMINI_API_KEY for OAuth isolation, got: {}",
        agy_out.final_text
    );
    assert!(
        agy_out.final_text.contains(&format!("custom={custom_val}")),
        "Antigravity ACP should still receive non-stripped vault vars: {}",
        agy_out.final_text
    );

    // 3. Codex CLI driver receives stored vault key AND scrubs secrets from transport errors.
    let codex_ok = r#"
printf '{"type":"thread.started","thread_id":"codex-env-1"}\n'
printf '{"type":"item.completed","item":{"id":"m1","type":"agent_message","text":"codex=%s"}}\n' "${SWARM_T2_VAULT_PROBE_KEY:-MISSING}"
"#;
    let codex_out = CodexCliDriver::with_hub_home(hub_home.clone())
        .run_turn(base_req(
            "codex",
            vec!["sh".to_owned(), "-c".to_owned(), codex_ok.to_owned()],
        ))
        .await
        .expect("codex env turn");
    assert_eq!(codex_out.final_text, format!("codex={custom_val}"));
    let codex_err_script = r#"
printf 'auth failed for token=%s\n' "${SWARM_T2_VAULT_PROBE_KEY:-MISSING}" >&2
exit 1
"#;
    let codex_err = CodexCliDriver::with_hub_home(hub_home.clone())
        .run_turn(base_req(
            "codex",
            vec![
                "sh".to_owned(),
                "-c".to_owned(),
                codex_err_script.to_owned(),
            ],
        ))
        .await
        .expect_err("codex error turn must fail");
    let codex_err_str = codex_err.to_string();
    assert!(!codex_err_str.contains(custom_val));
    assert!(codex_err_str.contains("[REDACTED]"));

    // 4. Pi RPC driver receives stored vault key.
    let pi_script = r#"
IFS= read -r _cmd
printf '{"id":"prompt-1","type":"response","command":"prompt","success":true,"data":{"sessionId":"pi-env-1"}}\n'
printf '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"pi=%s"}}\n' "${SWARM_T2_VAULT_PROBE_KEY:-MISSING}"
printf '{"type":"agent_end","messages":[]}\n'
"#;
    let pi_out = PiRpcDriver::with_hub_home(hub_home.clone())
        .run_turn(base_req(
            "pi",
            vec!["sh".to_owned(), "-c".to_owned(), pi_script.to_owned()],
        ))
        .await
        .expect("pi env turn");
    assert_eq!(pi_out.final_text, format!("pi={custom_val}"));
    // 5. Claude CLI driver receives stored vault key.
    let claude_script = r#"
printf '{"type":"result","session_id":"claude-env-1","result":"claude=%s"}\n' "${SWARM_T2_VAULT_PROBE_KEY:-MISSING}"
"#;
    let claude_out = ClaudeCliDriver::with_hub_home(hub_home.clone())
        .run_turn(base_req(
            "claude",
            vec!["sh".to_owned(), "-c".to_owned(), claude_script.to_owned()],
        ))
        .await
        .expect("claude env turn");
    assert_eq!(claude_out.final_text, format!("claude={custom_val}"));
}

#[cfg(unix)]
#[tokio::test]
async fn swarm_hub_open_with_custom_hub_home_binds_default_multi_driver_executor() {
    // Regression test for `--hub-home /x`: even when the caller constructs `MultiDriverExecutor::new()`
    // (as `cmd_ui` does), `SwarmHub::open(custom_hub_home, executor)` MUST bind every driver in the
    // executor to `custom_hub_home` so saved vault keys reach spawned workers and smoke tests.
    let tmp = TempDir::new().expect("tempdir");
    let custom_hub_home = tmp.path().join("custom-hub-home");
    let executor = Arc::new(MultiDriverExecutor::new());
    let hub = Arc::new(
        SwarmHub::open(custom_hub_home.clone(), Arc::clone(&executor))
            .expect("open hub with custom hub_home"),
    );

    let key = "SWARM_T2_CUSTOM_HUB_HOME_KEY";
    let secret = "sk-custom-hub-home-vault-secret-7777";
    hub.save_secret(key, secret)
        .expect("save secret into custom hub_home");

    // 1. Hub smoke test (`test_provider_model`) through the bound MultiDriverExecutor sees the secret.
    let codex_check = r#"
if [ "${SWARM_T2_CUSTOM_HUB_HOME_KEY:-}" = "sk-custom-hub-home-vault-secret-7777" ]; then
  printf '{"type":"item.completed","item":{"id":"m1","type":"agent_message","text":"MATCHED_CUSTOM_HUB_HOME"}}\n'
else
  printf '{"type":"item.completed","item":{"id":"m1","type":"agent_message","text":"MISMATCH"}}\n'
fi
"#;
    let smoke = hub
        .test_provider_model(ProviderSmokeTestRequest {
            driver: "codex".to_owned(),
            provider: "codex".to_owned(),
            model: "gpt-5".to_owned(),
            command: vec!["sh".to_owned(), "-c".to_owned(), codex_check.to_owned()],
            billing: None,
        })
        .await
        .expect("smoke test with bound executor");
    assert!(smoke.ok, "expected smoke ok, got {smoke:?}");
    assert_eq!(smoke.output, "MATCHED_CUSTOM_HUB_HOME");
    // 2. Direct worker turns through the SAME `Arc<MultiDriverExecutor>` (as passed into SwarmSupervisor)
    //    receive the custom hub_home secret across `acp`, `pi`, and `claude` too.
    let run_dir = tmp.path().join("run");
    fs::create_dir_all(&run_dir).expect("mkdir run_dir");
    let make_req = |driver: &str, script: &str| TurnRequest {
        member: MemberName::coordinator(),
        role: RoleId::Coordinator,
        driver: driver.to_owned(),
        model: String::new(),
        acp_command: vec!["sh".to_owned(), "-c".to_owned(), script.to_owned()],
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
        read_only: true,
        keep_warm: false,
        reasoning_effort: None,
        activity_tx: None,
    };

    let acp_script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"authMethods":[]}}\n' ;;
    *'"method":"session/new"'*) printf '{"jsonrpc":"2.0","id":3,"result":{"sessionId":"s1"}}\n' ;;
    *'"method":"session/prompt"'*)
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"%s"}}}}\n' "${SWARM_T2_CUSTOM_HUB_HOME_KEY:-MISSING}"
      printf '{"jsonrpc":"2.0","id":5,"result":{"stopReason":"end_turn"}}\n'
      exit 0
      ;;
  esac
done
"#;
    let acp_out = executor
        .execute_turn(make_req("acp", acp_script))
        .await
        .expect("bound acp turn");
    assert_eq!(acp_out.final_text, secret);

    let pi_script = r#"
IFS= read -r _cmd
printf '{"id":"prompt-1","type":"response","command":"prompt","success":true,"data":{"sessionId":"p1"}}\n'
printf '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"%s"}}\n' "${SWARM_T2_CUSTOM_HUB_HOME_KEY:-MISSING}"
printf '{"type":"agent_end","messages":[]}\n'
"#;
    let pi_out = executor
        .execute_turn(make_req("pi", pi_script))
        .await
        .expect("bound pi turn");
    assert_eq!(pi_out.final_text, secret);

    let claude_script = r#"
printf '{"type":"result","session_id":"c1","result":"%s"}\n' "${SWARM_T2_CUSTOM_HUB_HOME_KEY:-MISSING}"
"#;
    let claude_out = executor
        .execute_turn(make_req("claude", claude_script))
        .await
        .expect("bound claude turn");
    assert_eq!(claude_out.final_text, secret);
}
