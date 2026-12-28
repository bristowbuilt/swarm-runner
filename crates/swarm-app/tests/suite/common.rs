//! Shared fixtures: a real temp git repo with a shell jig, a temp Hub home, an `AppService`
//! over a mock agent driver and a mock GitHub, and helpers to call the router.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use serde_json::{Value, json};
use swarm_app::{
    AppService, HubMcpTarget, LaunchRunRequest, LaunchRunResponse, RegisterRepoRequest,
    RunSnapshotResponse, UpdateRepoRequest, build_router, handle_hub_mcp_message,
};
use swarm_checks::ProjectCheckRegistry;
use swarm_core::controls::Actor;
use swarm_core::ids::RunId;
use swarm_core::ports::{DriverKind, TurnOutcome, TurnRequest};
use swarm_core::scheduler::{RunSnapshot, RunState};
use swarm_core::types::{Rigour, RoleId, UsageMetrics};
use swarm_drivers::recovery::RecoveryPolicy;
use swarm_drivers::{DriverError, MockDriverExecutor};
use swarm_engine::EngineOptions;
use swarm_github::MockGithubClient;
use tempfile::TempDir;
use tower::ServiceExt;

pub(crate) type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub(crate) const WAIT: Duration = Duration::from_secs(120);

const JIG: &str = "#!/bin/sh\nexit 0\n";
const OWNER_CONFIG: &str = "[sandbox]\nmode = \"off\"\n\n\
[models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\n";

pub(crate) fn git(dir: &Path, args: &[&str]) -> Res<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() {
        return Err(format!("git {args:?}: {}", String::from_utf8_lossy(&out.stderr)).into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

pub(crate) fn write(dir: &Path, rel: &str, body: &str) -> Res<()> {
    let path = dir.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, body)?;
    Ok(())
}

pub(crate) fn executable(path: &Path, body: &str) -> Res<()> {
    std::fs::write(path, body)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

pub(crate) fn fake_tlc_path(dir: &Path) -> PathBuf {
    #[cfg(not(windows))]
    {
        dir.join("fake-tlc")
    }
    #[cfg(windows)]
    {
        dir.join("fake-tlc.cmd")
    }
}

pub(crate) fn write_fake_tlc(dir: &Path, log: Option<&Path>) -> Res<PathBuf> {
    let path = fake_tlc_path(dir);
    #[cfg(not(windows))]
    {
        let body = match log {
            Some(log) => format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
                log.display()
            ),
            None => "#!/bin/sh\nexit 0\n".to_owned(),
        };
        executable(&path, &body)?;
    }
    #[cfg(windows)]
    {
        let body = match log {
            Some(log) => format!("@echo %*>>\"{}\"\r\n@exit /b 0\r\n", log.display()),
            None => "@exit /b 0\r\n".to_owned(),
        };
        std::fs::write(&path, body)?;
    }
    Ok(path)
}

pub(crate) fn init_git_repo(repo: &Path, origin: Option<&Path>) -> Res<()> {
    std::fs::create_dir_all(repo)?;
    git(repo, &["init", "-q", "-b", "main"])?;
    for (k, v) in [
        ("user.name", "Owner"),
        ("user.email", "owner@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        git(repo, &["config", k, v])?;
    }
    if let Some(bare) = origin {
        std::fs::create_dir_all(bare)?;
        git(bare, &["init", "--bare", "-q"])?;
        git(repo, &["remote", "add", "origin", &bare.to_string_lossy()])?;
    }
    Ok(())
}

pub(crate) fn base_engine_opts(home: &Path, drivers: Vec<DriverKind>) -> EngineOptions {
    let mut opts = EngineOptions::new(home);
    opts.global_config_path = Some(home.join("owner-config.toml"));
    opts.available_drivers = Some(drivers);
    opts.turn_timeout = Duration::from_secs(60);
    opts.check_timeout = Duration::from_secs(60);
    opts.recovery = RecoveryPolicy {
        retry_backoff: Duration::from_millis(5),
        rate_limit_backoff: Duration::from_millis(5),
        max_rate_limit_retries: 1,
    };
    opts.spec_test_command = Some(vec!["true".to_owned()]);
    opts.mcp_bridge_command = Some(vec!["/bin/false".to_owned()]);
    opts
}

pub(crate) async fn mcp_call(t: &HubMcpTarget, name: &str, args: Value) -> Result<Value, String> {
    let msg = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": name, "arguments": args }
    });
    let reply = handle_hub_mcp_message(t, &msg)
        .await
        .ok_or_else(|| "no reply".to_owned())?;
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    if reply["result"]["isError"] == true {
        return Err(text);
    }
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

pub(crate) async fn wait_snapshot(
    service: &AppService,
    run_id: &RunId,
    pred: impl Fn(&RunSnapshot) -> bool,
) -> Res<RunSnapshotResponse> {
    let start = Instant::now();
    loop {
        let resp = service.run_snapshot(run_id).await?;
        if pred(&resp.snapshot) {
            return Ok(resp);
        }
        if start.elapsed() > WAIT {
            return Err(format!("timed out in state {:?}", resp.snapshot.state).into());
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

pub(crate) async fn register_and_launch(
    service: &AppService,
    repo: &Path,
    github: bool,
    title: &str,
    rigour: Rigour,
    max_cost_usd: Option<f64>,
) -> Res<LaunchRunResponse> {
    let reg = service
        .register_repo(
            RegisterRepoRequest {
                path: repo.to_string_lossy().into_owned(),
                name: None,
            },
            Actor::Owner,
        )
        .await?;
    if github {
        service
            .update_repo(
                &reg.id,
                UpdateRepoRequest {
                    default_base_branch: None,
                    github_enabled: Some(true),
                    ..UpdateRepoRequest::default()
                },
                Actor::Owner,
            )
            .await?;
    }
    Ok(service
        .launch_run(
            LaunchRunRequest {
                repo_id: reg.id,
                title: title.to_owned(),
                goal: title.to_owned(),
                rigour,
                max_cost_usd,
                opt_in_flags: BTreeSet::new(),
                models: None,
            },
            Actor::Owner,
        )
        .await?)
}

/// Plays every role instantly; builders block while `hold` is set (so a run stays live).
fn respond(req: &TurnRequest, hold: &AtomicBool) -> Result<TurnOutcome, DriverError> {
    let text = match req.role {
        RoleId::Coordinator if req.prompt.contains("tool `submit_spec_brief`") => {
            r#"{"requirements":[{"id":"R1","summary":"Deliver task","source":"goal"}],"invariants":[{"id":"I1","rule":"Keep clean","source":"goal"}],"existing_patterns":[],"non_goals":[]}"#
                .to_owned()
        }
        RoleId::Coordinator => {
            r#"{"tickets":[{"id":"t1","title":"Ticket t1","goal":"build t1","owned_paths":["src/t1.*"],"covers_requirements":["R1"],"must_haves":["m1","m2"],"acceptance_scenarios":["s1","s2","s3"]}]}"#
                .to_owned()
        }
        RoleId::Builder => {
            let start = Instant::now();
            while hold.load(Ordering::SeqCst) && start.elapsed() < WAIT {
                std::thread::sleep(Duration::from_millis(20));
            }
            let id = req.member.as_str().trim_start_matches("build-");
            let ws = Path::new(&req.workspace_path);
            let file = ws.join(format!("src/{id}.txt"));
            std::fs::create_dir_all(file.parent().unwrap_or(Path::new(".")))
                .and_then(|()| std::fs::write(&file, format!("done-{id}\n")))
                .map_err(|e| DriverError::Protocol(format!("mock fs: {e}")))?;
            if req.prompt
                .split_once("\n# Reply\n")
                .is_some_and(|(_, reply)| reply.contains("scenario_tests"))
            {
                let test_body = format!(
                    "#[test]\nfn test_{id}_s1() {{ assert_eq!(done_{id}(), \"ok\"); }}\n\
                     #[test]\nfn test_{id}_s2() {{ assert_eq!(done_{id}(), \"ok\"); }}\n\
                     #[test]\nfn test_{id}_s3() {{ assert_eq!(done_{id}(), \"ok\"); }}\n"
                );
                let test_file = ws.join(format!("src/{id}.rs"));
                std::fs::write(&test_file, test_body)
                    .map_err(|e| DriverError::Protocol(format!("mock fs: {e}")))?;
                return Ok(MockDriverExecutor::completed(
                    &format!("sess-{}", req.member),
                    &serde_json::json!({
                        "summary": "built",
                        "scenario_tests": [
                            {"scenario": "s1", "test": format!("test_{id}_s1")},
                            {"scenario": "s2", "test": format!("test_{id}_s2")},
                            {"scenario": "s3", "test": format!("test_{id}_s3")},
                        ]
                    })
                    .to_string(),
                    UsageMetrics {
                        input_tokens: 100,
                        output_tokens: 10,
                        cost_usd: Some(1.0),
                        ..UsageMetrics::default()
                    },
                ));
            }
            r#"{"summary":"built"}"#.to_owned()
        }
        RoleId::SpecAuthor | RoleId::Verifier => {
            let reviewed: Vec<String> = req
                .prompt
                .split_once("### Hand-written files to review")
                .map(|(_, rest)| {
                    rest.lines()
                        .skip(1)
                        .take_while(|l| !l.starts_with('#') && !l.trim().is_empty())
                        .filter_map(|l| l.strip_prefix("- `")?.split_once('`').map(|(p, _)| p.to_owned()))
                        .collect()
                })
                .unwrap_or_default();
            serde_json::json!({"approved": true, "summary": "ok", "reviewed_files": reviewed})
                .to_string()
        }
    };
    let session = format!("sess-{}", req.member);
    let usage = UsageMetrics {
        input_tokens: 100,
        output_tokens: 10,
        cost_usd: Some(1.0),
        ..UsageMetrics::default()
    };
    Ok(MockDriverExecutor::completed(&session, &text, usage))
}

/// One Hub over a fresh repo and home.
pub(crate) struct Hub {
    _tmp: TempDir,
    pub repo: PathBuf,
    pub home: PathBuf,
    pub hold: Arc<AtomicBool>,
    pub github: Arc<MockGithubClient>,
    pub service: Arc<AppService>,
    pub router: Router,
}

impl Hub {
    pub(crate) async fn new() -> Res<Self> {
        Self::with_ui(None).await
    }

    /// A Hub serving the SPA build in `ui` (when given).
    pub(crate) async fn with_ui(ui: Option<PathBuf>) -> Res<Self> {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("hub");
        std::fs::create_dir_all(&repo)?;
        git(&repo, &["init", "-q", "-b", "main"])?;
        for (k, v) in [
            ("user.name", "Owner"),
            ("user.email", "owner@example.com"),
            ("commit.gpgsign", "false"),
        ] {
            git(&repo, &["config", k, v])?;
        }
        write(&repo, ".swarm.toml", "[project]\njigs = [\"sh\"]\n")?;
        write(&repo, ".swarm/jigs/sh/check", JIG)?;
        write(&repo, "src/base.txt", "base\n")?;
        git(&repo, &["add", "-A"])?;
        git(&repo, &["commit", "-q", "-m", "initial"])?;
        write(&home, "owner-config.toml", OWNER_CONFIG)?;

        let mut opts = EngineOptions::new(&home);
        opts.global_config_path = Some(home.join("owner-config.toml"));
        opts.available_drivers = Some(vec![DriverKind::ClaudeCli]);
        opts.turn_timeout = Duration::from_secs(150);
        opts.check_timeout = Duration::from_secs(60);
        opts.recovery = RecoveryPolicy {
            retry_backoff: Duration::from_millis(5),
            rate_limit_backoff: Duration::from_millis(5),
            max_rate_limit_retries: 1,
        };
        opts.spec_test_command = Some(vec!["true".to_owned()]);
        opts.mcp_bridge_command = Some(vec!["/bin/false".to_owned()]);

        let hold = Arc::new(AtomicBool::new(false));
        let gate = Arc::clone(&hold);
        let mock = MockDriverExecutor::with_handler(move |req| respond(req, &gate));
        let github = Arc::new(MockGithubClient::new());
        let service = AppService::open(
            opts,
            Arc::new(mock),
            ProjectCheckRegistry::new(),
            Arc::clone(&github) as Arc<dyn swarm_github::GithubClient>,
        )
        .await?;
        let service = Arc::new(service.with_ui_dist_dir(ui));
        let router = build_router(Arc::clone(&service));
        Ok(Self {
            _tmp: tmp,
            repo,
            home,
            hold,
            github,
            service,
            router,
        })
    }

    /// `Bearer <hub token>`.
    pub(crate) fn bearer(&self) -> String {
        format!("Bearer {}", self.service.hub_token())
    }

    /// `method uri` with an optional JSON body, extra headers and the Hub token.
    pub(crate) async fn call_with(
        &self,
        method: Method,
        uri: &str,
        body: Option<Value>,
        headers: &[(&str, &str)],
    ) -> Res<(StatusCode, Value)> {
        let bearer = self.bearer();
        let mut all = vec![("authorization", bearer.as_str())];
        all.extend_from_slice(headers);
        self.call_anon(method, uri, body, &all).await
    }

    /// [`Self::call_with`] without the Hub token.
    pub(crate) async fn call_anon(
        &self,
        method: Method,
        uri: &str,
        body: Option<Value>,
        headers: &[(&str, &str)],
    ) -> Res<(StatusCode, Value)> {
        let mut req = Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        let req = match body {
            Some(body) => req
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))?,
            None => req.body(Body::empty())?,
        };
        let resp = self.router.clone().oneshot(req).await?;
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await?;
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        Ok((status, value))
    }

    pub(crate) async fn call(
        &self,
        method: Method,
        uri: &str,
        body: Option<Value>,
    ) -> Res<(StatusCode, Value)> {
        self.call_with(method, uri, body, &[]).await
    }

    /// Registers the fixture repo over HTTP and returns its id.
    pub(crate) async fn register(&self) -> Res<String> {
        let path = self.repo.to_string_lossy().into_owned();
        let body = serde_json::json!({ "path": path });
        let (status, repo) = self.call(Method::POST, "/api/repos", Some(body)).await?;
        assert_eq!(status, StatusCode::OK, "{repo}");
        Ok(repo["id"].as_str().ok_or("no repo id")?.to_owned())
    }

    /// Polls the run until `pred` holds for its state.
    pub(crate) async fn wait_state(
        &self,
        run: &str,
        pred: impl Fn(RunState) -> bool,
    ) -> Res<RunState> {
        let run = RunId::parse(run)?;
        let start = Instant::now();
        loop {
            let state = self.service.engine().snapshot(&run).await?.state;
            if pred(state) {
                return Ok(state);
            }
            if start.elapsed() > WAIT {
                return Err(format!("timed out in state {state:?}").into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub(crate) async fn shutdown(&self) {
        self.hold.store(false, Ordering::SeqCst);
        self.service.shutdown().await;
    }
}
