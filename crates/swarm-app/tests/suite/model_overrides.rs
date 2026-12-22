//! Integration tests for per-run model overrides and `VerifierLens` reassignment across
//! HTTP and `hub-mcp`: custom-command authorization, cross-family enforcement, restart
//! persistence of `models_override`, and `Member > Lens > Role` precedence.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use serde_json::{Value, json};
use swarm_app::{AppService, HubMcpTarget, RegisterRepoRequest, build_router};
use swarm_checks::ProjectCheckRegistry;
use swarm_core::controls::Actor;
use swarm_core::ids::RunId;
use swarm_core::ports::{DriverKind, TurnOutcome, TurnRequest};
use swarm_core::scheduler::RunState;
use swarm_core::types::{RoleId, UsageMetrics, VerifierLens};
use swarm_drivers::{DriverError, MockDriverExecutor};
use swarm_github::MockGithubClient;
use tempfile::TempDir;
use tower::ServiceExt;

use crate::common::{
    Res, WAIT, base_engine_opts, git, init_git_repo, mcp_call, wait_snapshot, write,
};

const MULTI_CONFIG: &str = "[sandbox]\nmode = \"off\"\n\n\
[models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-base\"\n\n\
[models.roles.builder]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-builder\"\n\n\
[models.roles.verifier]\ndriver = \"acp\"\nprovider = \"antigravity\"\nmodel = \"gemini-verifier\"\n";

fn respond_standard(req: &TurnRequest) -> Result<TurnOutcome, DriverError> {
    let text = match (req.role, req.lens) {
        (RoleId::Coordinator, _) if req.prompt.contains("tool `submit_spec_brief`") => {
            r#"{"requirements":[{"id":"R1","summary":"Deliver task","source":"goal"}],"invariants":[{"id":"I1","rule":"Keep clean","source":"goal"}],"existing_patterns":[],"non_goals":[]}"#
        }
        (RoleId::Coordinator, _) => {
            r#"{"tickets":[{"id":"t1","title":"Ticket t1","goal":"build t1","owned_paths":["src/t1.*"],"covers_requirements":["R1"],"must_haves":["m1","m2"],"acceptance_scenarios":["s1","s2","s3"]}]}"#
        }
        (RoleId::Builder, _) => {
            let file = Path::new(&req.workspace_path).join("src/t1.txt");
            std::fs::create_dir_all(file.parent().unwrap_or(Path::new(".")))
                .and_then(|()| {
                    std::fs::write(
                        &file,
                        "done\ncheck() { grep -q \"$2\" \"$1\"; }\n\
                         test_s1() { check src/base.txt base; }\n\
                         test_s2() { check src/base.txt base; }\n\
                         test_s3() { check src/base.txt base; }\n",
                    )
                })
                .map_err(|e| DriverError::Protocol(format!("mock fs: {e}")))?;
            r#"{"summary":"built","scenario_tests":[{"scenario":"s1","test":"test_s1"},{"scenario":"s2","test":"test_s2"},{"scenario":"s3","test":"test_s3"}]}"#
        }
        (RoleId::Verifier, Some(VerifierLens::PlanReview)) => r#"{"verdict":"approve"}"#,
        (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => {
            r#"{"findings":[],"reviewed_files":["src/t1.txt"]}"#
        }
        _ => r#"{"approved":true,"summary":"ok","reviewed_files":["src/t1.txt"]}"#,
    };
    let usage = UsageMetrics {
        input_tokens: 50,
        output_tokens: 5,
        ..UsageMetrics::default()
    };
    Ok(MockDriverExecutor::completed(
        &format!("sess-{}", req.member),
        text,
        usage,
    ))
}

pub(crate) struct ModelHub {
    _tmp: TempDir,
    pub(crate) home: std::path::PathBuf,
    pub(crate) repo_id: String,
    pub(crate) hold: Arc<AtomicBool>,
    entered: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<TurnRequest>>>,
    service: Arc<AppService>,
    router: Router,
    mcp: HubMcpTarget,
}

impl ModelHub {
    pub(crate) async fn new() -> Res<Self> {
        let tmp = tempfile::tempdir()?;
        let (repo, home) = (tmp.path().join("repo"), tmp.path().join("hub"));
        init_git_repo(&repo, None)?;
        write(&repo, ".swarm.toml", "[project]\njigs = [\"sh\"]\n")?;
        write(&repo, ".swarm/jigs/sh/check", "#!/bin/sh\nexit 0\n")?;
        write(&repo, "src/base.txt", "base\n")?;
        git(&repo, &["add", "-A"])?;
        git(&repo, &["commit", "-q", "-m", "initial"])?;
        write(&home, "owner-config.toml", MULTI_CONFIG)?;

        let (hold, entered) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let requests = Arc::new(Mutex::new(Vec::new()));
        let service = open_service(
            &home,
            Arc::clone(&hold),
            Arc::clone(&entered),
            Arc::clone(&requests),
            false,
        )
        .await?;
        let reg = RegisterRepoRequest {
            path: repo.to_string_lossy().into_owned(),
            name: None,
        };
        let repo_id = service
            .register_repo(reg, Actor::Owner)
            .await?
            .id
            .to_string();
        let router = build_router(Arc::clone(&service));
        let mcp = HubMcpTarget::Local(Arc::clone(&service));
        Ok(Self {
            _tmp: tmp,
            home,
            repo_id,
            hold,
            entered,
            requests,
            service,
            router,
            mcp,
        })
    }

    pub(crate) async fn post(
        &self,
        uri: &str,
        body: Value,
        actor: Option<&str>,
    ) -> Res<(StatusCode, Value)> {
        let bearer = format!("Bearer {}", self.service.hub_token());
        let mut req = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header("authorization", bearer)
            .header("content-type", "application/json");
        if let Some(a) = actor {
            req = req.header("x-swarm-actor", a);
        }
        let resp = self
            .router
            .clone()
            .oneshot(req.body(Body::from(body.to_string()))?)
            .await?;
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await?;
        Ok((
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        ))
    }

    pub(crate) async fn pause_after_kickoff(&self, run_id: &str, actor: Actor) -> Res<()> {
        let id = RunId::parse(run_id)?;
        let start = std::time::Instant::now();
        while !self.entered.load(Ordering::SeqCst) {
            if start.elapsed() > WAIT {
                return Err("timed out waiting for coordinator turn".into());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.service.pause_run(&id, actor).await?;
        self.hold.store(false, Ordering::SeqCst);
        wait_snapshot(&self.service, &id, |s| s.state == RunState::Paused).await?;
        Ok(())
    }

    fn recorded(&self) -> Vec<TurnRequest> {
        self.requests.lock().map(|g| g.clone()).unwrap_or_default()
    }

    pub(crate) async fn shutdown(&self) {
        self.hold.store(false, Ordering::SeqCst);
        self.service.shutdown().await;
    }
}

pub(crate) async fn open_service(
    home: &Path,
    hold: Arc<AtomicBool>,
    entered: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<TurnRequest>>>,
    resume_runs: bool,
) -> Res<Arc<AppService>> {
    let mut opts = base_engine_opts(
        home,
        vec![DriverKind::ClaudeCli, DriverKind::Acp, DriverKind::CodexCli],
    );
    opts.resume_runs = resume_runs;
    let mock = MockDriverExecutor::with_handler(move |req| {
        if let Ok(mut log) = requests.lock() {
            log.push(req.clone());
        }
        if req.role == RoleId::Coordinator {
            entered.store(true, Ordering::SeqCst);
            let start = std::time::Instant::now();
            while hold.load(Ordering::SeqCst) && start.elapsed() < WAIT {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        respond_standard(req)
    });
    let svc = AppService::open(
        opts,
        Arc::new(mock),
        ProjectCheckRegistry::new(),
        Arc::new(MockGithubClient::new()),
    )
    .await?;
    Ok(Arc::new(svc))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http_and_mcp_per_run_models_and_custom_command_authority() -> Res<()> {
    let h = ModelHub::new().await?;
    let custom_cmd = json!(["/custom/claude-wrap", "--safe"]);

    // Unknown field in HTTP models body -> 400.
    let (st, err) = h.post(
        "/api/runs",
        json!({ "repo_id": h.repo_id, "goal": "bad", "rigour": "tweak", "models": { "bogus": true } }),
        None,
    ).await?;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{err}");

    // Agent HTTP launch with custom command -> 409.
    let cmd_body = json!({
        "repo_id": h.repo_id, "goal": "cmd", "rigour": "tweak",
        "models": { "roles": { "builder": {
            "driver": "claude_cli", "provider": "anthropic", "model": "claude-cmd", "command": custom_cmd
        } } }
    });
    let (st, err) = h.post("/api/runs", cmd_body.clone(), Some("agent")).await?;
    assert_eq!(st, StatusCode::CONFLICT, "{err}");
    assert!(
        err["error"].as_str().unwrap_or("").contains("owner"),
        "{err}"
    );

    // Agent HTTP launch without custom command -> 200.
    let (st, agent_ok) = h.post(
        "/api/runs",
        json!({
            "repo_id": h.repo_id, "goal": "agent ok", "rigour": "tweak",
            "models": { "default": { "driver": "acp", "provider": "antigravity", "model": "gemini-agent" } }
        }),
        Some("agent"),
    ).await?;
    assert_eq!(st, StatusCode::OK, "{agent_ok}");
    let agent_id = RunId::parse(agent_ok["run_id"].as_str().ok_or("no run_id")?)?;
    let snap = wait_snapshot(&h.service, &agent_id, |s| s.state.is_terminal()).await?;
    assert_eq!(
        snap.controls.role_models[&RoleId::Coordinator].model,
        "gemini-agent"
    );

    // hub-mcp launch_run rejects invalid JSON, unknown fields, and custom commands.
    for (label, models_str, want) in [
        ("invalid json", "{not-json", "invalid 'models' JSON"),
        ("unknown field", r#"{"extra":1}"#, "unknown field"),
        (
            "custom command",
            r#"{"roles":{"builder":{"driver":"claude_cli","provider":"anthropic","model":"m","command":["/bin/true"]}}}"#,
            "owner",
        ),
    ] {
        let err = mcp_call(
            &h.mcp,
            "launch_run",
            json!({ "repo_id": h.repo_id, "goal": "g", "rigour": "tweak", "models": models_str }),
        )
        .await
        .err()
        .ok_or_else(|| format!("expected failure for {label}"))?;
        assert!(
            err.contains(want),
            "{label}: expected '{want}', got '{err}'"
        );
    }

    // hub-mcp launch_run with valid models JSON succeeds and applies overrides.
    let valid_models = json!({
        "default": { "driver": "acp", "provider": "antigravity", "model": "gemini-mcp" },
        "roles": { "builder": { "driver": "claude_cli", "provider": "anthropic", "model": "claude-mcp-build" } }
    }).to_string();
    let mcp_run = mcp_call(&h.mcp, "launch_run", json!({ "repo_id": h.repo_id, "goal": "mcp ok", "rigour": "tweak", "models": valid_models }))
        .await?["run_id"].as_str().ok_or("no mcp run_id")?.to_owned();
    let mcp_snap = wait_snapshot(&h.service, &RunId::parse(&mcp_run)?, |s| {
        s.state.is_terminal()
    })
    .await?;
    assert_eq!(
        mcp_snap.controls.role_models[&RoleId::Builder].model,
        "claude-mcp-build"
    );
    assert_eq!(
        mcp_snap.controls.role_models[&RoleId::Coordinator].model,
        "gemini-mcp"
    );
    assert!(
        h.recorded()
            .iter()
            .any(|r| r.role == RoleId::Builder && r.model == "claude-mcp-build")
    );

    // Owner HTTP launch with custom command succeeds and passes command to driver.
    let (st, owner_ok) = h.post("/api/runs", cmd_body, None).await?;
    assert_eq!(st, StatusCode::OK, "{owner_ok}");
    let owner_id = RunId::parse(owner_ok["run_id"].as_str().ok_or("no owner run_id")?)?;
    wait_snapshot(&h.service, &owner_id, |s| s.state.is_terminal()).await?;
    let owner_turn = h
        .recorded()
        .into_iter()
        .find(|r| r.role == RoleId::Builder && r.model == "claude-cmd")
        .ok_or("missing owner turn")?;
    assert_eq!(
        owner_turn.command,
        Some(vec!["/custom/claude-wrap".to_owned(), "--safe".to_owned()])
    );

    h.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_launch_treats_whitespace_models_as_none() -> Res<()> {
    let h = ModelHub::new().await?;
    let blank_run = mcp_call(
        &h.mcp,
        "launch_run",
        json!({ "repo_id": h.repo_id, "goal": "mcp blank", "rigour": "tweak", "models": "   " }),
    )
    .await?["run_id"]
        .as_str()
        .ok_or("no blank run_id")?
        .to_owned();
    let blank_snap = wait_snapshot(&h.service, &RunId::parse(&blank_run)?, |s| {
        s.state.is_terminal()
    })
    .await?;
    assert!(blank_snap.snapshot.models_override.is_none());
    assert_eq!(
        blank_snap.controls.role_models[&RoleId::Builder].model,
        "claude-builder"
    );
    h.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lens_cross_family_enforcement_and_mcp_exclusivity() -> Res<()> {
    let h = ModelHub::new().await?;
    h.hold.store(true, Ordering::SeqCst);
    let (st, launched) = h
        .post(
            "/api/runs",
            json!({ "repo_id": h.repo_id, "goal": "lens rules", "rigour": "standard" }),
            None,
        )
        .await?;
    assert_eq!(st, StatusCode::OK, "{launched}");
    let run = launched["run_id"].as_str().ok_or("no run_id")?.to_owned();
    h.pause_after_kickoff(&run, Actor::Agent).await?;

    // hub-mcp mutual exclusivity & unknown lens checks.
    for (label, args, want) in [
        (
            "none",
            json!({ "run_id": run, "provider": "openai", "model": "gpt-5" }),
            "one of 'role', 'lens', or 'member'",
        ),
        (
            "role+lens",
            json!({ "run_id": run, "role": "verifier", "lens": "diff_review", "provider": "openai", "model": "gpt-5" }),
            "only one",
        ),
        (
            "lens+member",
            json!({ "run_id": run, "lens": "diff_review", "member": "judge-1-1", "provider": "openai", "model": "gpt-5" }),
            "only one",
        ),
        (
            "role+member",
            json!({ "run_id": run, "role": "verifier", "member": "judge-1-1", "provider": "openai", "model": "gpt-5" }),
            "only one",
        ),
        (
            "all three",
            json!({ "run_id": run, "role": "verifier", "lens": "diff_review", "member": "judge-1-1", "provider": "openai", "model": "gpt-5" }),
            "only one",
        ),
        (
            "bad lens",
            json!({ "run_id": run, "lens": "no_such_lens", "provider": "openai", "model": "gpt-5" }),
            "unknown lens",
        ),
    ] {
        let err = mcp_call(&h.mcp, "reassign_model", args)
            .await
            .err()
            .ok_or_else(|| format!("expected failure for {label}"))?;
        assert!(
            err.contains(want),
            "{label}: expected '{want}', got '{err}'"
        );
    }

    // Cross-family rejection on DiffReview (matches Builder/Claude on Standard).
    let url = format!("/api/runs/{run}/models/reassign");
    let same = json!({ "target": { "kind": "lens", "name": "diff_review" }, "driver": "claude_cli", "provider": "anthropic", "model": "claude-same" });
    let (st, err) = h.post(&url, same, None).await?;
    assert_eq!(st, StatusCode::CONFLICT, "{err}");
    assert!(
        err["error"].as_str().unwrap_or("").contains("cross-family"),
        "{err}"
    );

    let mcp_err = mcp_call(&h.mcp, "reassign_model", json!({ "run_id": run, "lens": "diff_review", "driver": "claude_cli", "provider": "anthropic", "model": "claude-same" }))
        .await.err().ok_or("expected hub-mcp cross-family rejection")?;
    assert!(mcp_err.contains("cross-family"), "{mcp_err}");

    // The OpenAI slot is already occupied. Codex must obey council diversity.
    let err = mcp_call(&h.mcp, "reassign_model", json!({ "run_id": run, "lens": "blind_judge", "driver": "codex_cli", "provider": "openai", "model": "gpt-5" }))
        .await.err().ok_or("expected duplicate council family rejection")?;
    assert!(err.contains("cross-family council judge rule"), "{err}");

    // Valid cross-family lens reassign succeeds over hub-mcp.
    mcp_call(&h.mcp, "reassign_model", json!({ "run_id": run, "lens": "diff_review", "driver": "codex_cli", "provider": "openai", "model": "gpt-5-diff" })).await?;

    // Owner HTTP reassign may explicitly override cross-family rule.
    let (st, overridden) = h.post(
        &url,
        json!({ "target": { "kind": "lens", "name": "diff_review" }, "driver": "claude_cli", "provider": "anthropic", "model": "claude-override", "override_family_rule": true }),
        None,
    ).await?;
    assert_eq!(st, StatusCode::OK, "{overridden}");
    assert!(
        overridden["family_rule_override"].is_string(),
        "{overridden}"
    );

    h.service
        .cancel_run(&RunId::parse(&run)?, Actor::Owner)
        .await?;
    h.shutdown().await;
    Ok(())
}
