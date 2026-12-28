//! End-to-end Hub/AppService drills for step-record + PR summary council coverage (complete
//! and incomplete) and text-then-quota provider error quoting on step records and fault cards.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(unix)]
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use axum::routing::any;
use serde_json::json;
use swarm_app::{
    AppService, HubHttpClient, HubMcpTarget, LaunchRunRequest, PrLandRequest, RegisterRepoRequest,
    ResolveDecisionRequest, StepRecord, build_router,
};
use swarm_checks::ProjectCheckRegistry;
use swarm_core::controls::Actor::Owner;
use swarm_core::gates::DecisionKind;
#[cfg(unix)]
use swarm_core::ports::TurnStatus;
use swarm_core::ports::{DriverKind, TurnRequest};
#[cfg(unix)]
use swarm_core::scheduler::PauseReason;
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics, VerifierLens};
#[cfg(unix)]
use swarm_drivers::LiveDriverExecutor;
use swarm_drivers::{DriverError, MockDriverExecutor};
use swarm_github::MockGithubClient;
use tokio::net::TcpListener;
use tokio::sync::RwLock;
use tower::ServiceExt;

#[cfg(unix)]
use crate::common::executable;
use crate::common::{
    Res, WAIT, base_engine_opts, git, init_git_repo, mcp_call, register_and_launch, wait_snapshot,
    write,
};

pub(crate) fn repo_with_origin(tmp: &Path) -> Res<(PathBuf, PathBuf)> {
    let (origin, repo, home) = (tmp.join("origin.git"), tmp.join("repo"), tmp.join("hub"));
    init_git_repo(&repo, Some(&origin))?;
    std::fs::create_dir_all(&home)?;
    write(&repo, ".swarm.toml", "[project]\njigs = [\"sh\"]\n")?;
    write(&repo, ".swarm/jigs/sh/check", "#!/bin/sh\nexit 0\n")?;
    write(&repo, "src/base.txt", "base\n")?;
    git(&repo, &["add", "-A"])?;
    git(&repo, &["commit", "-q", "-m", "initial"])?;
    git(&repo, &["push", "-q", "-u", "origin", "main"])?;
    Ok((repo, home))
}

fn manifest_files(prompt: &str) -> Vec<String> {
    let Some((_, rest)) = prompt.split_once("### Hand-written files to review") else {
        return Vec::new();
    };
    rest.lines()
        .skip(1)
        .take_while(|l| !l.starts_with('#') && !l.trim().is_empty())
        .filter_map(|l| Some(l.strip_prefix("- `")?.split_once('`')?.0.to_owned()))
        .collect()
}

pub(crate) fn two_file_mock(
    with_sqlx: bool,
    incomplete_j1: bool,
    endless_p1: bool,
) -> Arc<MockDriverExecutor> {
    Arc::new(MockDriverExecutor::with_handler(
        move |req: &TurnRequest| {
            let ws = Path::new(&req.workspace_path);
            let text = match (req.role, req.lens) {
            (RoleId::Coordinator, _) if req.prompt.contains("tool `submit_spec_brief`") => {
                r#"{"requirements":[{"id":"R1","summary":"Deliver task","source":"goal"}],"invariants":[{"id":"I1","rule":"Keep clean","source":"goal"}],"existing_patterns":[],"non_goals":[]}"#
                    .to_owned()
            }
            (RoleId::Coordinator, _) => serde_json::json!({
                "tickets": [{
                    "id": "t1", "title": "Two files", "goal": "write files",
                    "owned_paths": if with_sqlx { vec!["src/**", ".sqlx/**"] } else { vec!["src/**"] },
                    "covers_requirements": ["R1"],
                    "must_haves": ["m1", "m2"],
                    "acceptance_scenarios": ["works", "edge", "err"],
                }]
            })
            .to_string(),
            (RoleId::Builder, _) => {
                if with_sqlx {
                    write(ws, ".sqlx/query-1.json", "{\"query\":\"select 1\"}\n")
                        .map_err(|e| DriverError::Protocol(e.to_string()))?;
                }
                write(
                    ws,
                    "src/a.rs",
                    "pub fn a() -> u8 { 1 }\n\
                     #[cfg(test)]\nmod tests {\n\
                     #[test] fn test_works() { assert_eq!(super::a(), 1); }\n\
                     #[test] fn test_edge() { assert_eq!(super::a(), 1); }\n\
                     #[test] fn test_err() { assert_ne!(super::a(), 0); }\n\
                     }\n",
                )
                .map_err(|e| DriverError::Protocol(e.to_string()))?;
                // A council fix changes something, but never the defect.
                let b = format!("pub fn b() -> u8 {{ 2 }} // {}\n", req.member);
                write(ws, "src/b.rs", &b).map_err(|e| DriverError::Protocol(e.to_string()))?;
                serde_json::json!({
                    "summary": "done",
                    "scenario_tests": [
                        {"scenario": "works", "test": "test_works"},
                        {"scenario": "edge", "test": "test_edge"},
                        {"scenario": "err", "test": "test_err"},
                    ]
                })
                .to_string()
            }
            (RoleId::Verifier, Some(VerifierLens::PlanReview)) => {
                r#"{"verdict":"approve"}"#.to_owned()
            }
            (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => {
                let reviewed = if incomplete_j1 && req.member.as_str() == "judge-1-1" {
                    vec!["src/a.rs".to_owned()]
                } else {
                    manifest_files(&req.prompt)
                };
                let findings = if endless_p1 && req.member.as_str().ends_with("-1") {
                    json!([{"severity": "P1", "file_path": "src/a.rs", "summary": "a() is\nwrong"}])
                } else {
                    json!([])
                };
                json!({"findings": findings, "reviewed_files": reviewed}).to_string()
            }
            (RoleId::Verifier, Some(VerifierLens::TraceAudit)) => {
                r#"{"verdicts":[{"finding_id":1,"verdict":"confirmed"}]}"#.to_owned()
            }
            _ => r#"{"approved":true,"summary":"ok"}"#.to_owned(),
        };
            Ok(MockDriverExecutor::completed(
                &format!("s-{}", req.member),
                &text,
                UsageMetrics::default(),
            ))
        },
    ))
}

pub(crate) async fn mock_service(
    home: &Path,
    mock: Arc<MockDriverExecutor>,
    github: Arc<MockGithubClient>,
) -> Res<AppService> {
    write(
        home,
        "owner-config.toml",
        "[sandbox]\nmode = \"off\"\n\n\
         [models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\n\n\
         [models.roles.verifier]\ndriver = \"claude_cli\"\nprovider = \"openai\"\nmodel = \"gpt-5\"\n",
    )?;
    let opts = base_engine_opts(home, vec![DriverKind::ClaudeCli]);
    Ok(AppService::open(opts, mock, ProjectCheckRegistry::new(), github).await?)
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn text_then_quota_turn_quotes_provider_error_on_step_record_and_fault_card() -> Res<()> {
    let _ = swarm_sandbox::platform::login_shell_path();
    let tmp = tempfile::tempdir()?;
    let (repo, home) = repo_with_origin(tmp.path())?;
    let agent = tmp.path().join("quota-agent.sh");
    let quota_msg = "Claude AI usage limit reached|1700000000";
    let partial_reply = "Already started editing src/t1.txt before hitting the cap.";
    executable(
        &agent,
        &format!(
            r#"#!/bin/sh
cat >/dev/null
printf '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"{partial_reply}"}}]}}}}\n'
printf '{{"type":"result","subtype":"error_during_execution","is_error":true,"result":"{quota_msg}","session_id":"sess-q1"}}\n'
"#
        ),
    )?;
    write(
        &home,
        "owner-config.toml",
        &format!(
            "[sandbox]\nmode = \"off\"\n\n\
             [models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\ncommand = [\"/bin/sh\", \"{}\"]\n",
            agent.display()
        ),
    )?;
    let mut opts = base_engine_opts(&home, vec![DriverKind::ClaudeCli]);
    opts.turn_timeout = Duration::from_secs(30);
    opts.check_timeout = Duration::from_secs(30);
    opts.recovery.max_rate_limit_retries = 0;
    let service = AppService::open(
        opts,
        Arc::new(LiveDriverExecutor::default()),
        ProjectCheckRegistry::new(),
        Arc::new(MockGithubClient::new()),
    )
    .await?;
    let run = register_and_launch(&service, &repo, false, "quota-quote", Rigour::Fast, None)
        .await?
        .run_id;
    let snap = wait_snapshot(&service, &run, |s| s.state == RunState::Paused)
        .await?
        .snapshot;
    assert_eq!(snap.pause_reason, Some(PauseReason::EnvironmentFault));
    let card = snap
        .decisions
        .iter()
        .find(|d| d.kind == DecisionKind::EnvironmentFault)
        .ok_or("expected EnvironmentFault card")?;
    assert!(card.body.contains(quota_msg) && card.body.contains(partial_reply));

    let steps = service.inspect_steps(&run, None).await?.steps;
    let (step_id, summary_err) = steps
        .iter()
        .find_map(|s| match s {
            StepRecord::Turn { id, turn } if turn.outcome == TurnStatus::QuotaExhausted => {
                Some((id.clone(), turn.error_message.clone()))
            }
            _ => None,
        })
        .ok_or("expected QuotaExhausted turn step")?;
    assert!(
        summary_err
            .as_deref()
            .unwrap_or_default()
            .contains(quota_msg)
    );
    let detail = service.inspect_steps(&run, Some(&step_id)).await?.steps;
    let [StepRecord::Turn { turn, .. }] = detail.as_slice() else {
        return Err("expected turn detail".into());
    };
    assert_eq!(turn.final_text, partial_reply);
    assert!(
        turn.error_message
            .as_deref()
            .unwrap_or_default()
            .contains(quota_msg)
    );
    service.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pr_summary_and_steps_show_complete_council_coverage_and_excluded_generated_files()
-> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, home) = repo_with_origin(tmp.path())?;
    let github = Arc::new(MockGithubClient::new());
    let service = mock_service(
        &home,
        two_file_mock(true, false, false),
        Arc::clone(&github),
    )
    .await?;
    let run = register_and_launch(
        &service,
        &repo,
        true,
        "pr-cov-complete",
        Rigour::Standard,
        None,
    )
    .await?
    .run_id;
    assert_eq!(
        service.engine().wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    let steps = service.inspect_steps(&run, None).await?.steps;
    let judge_covs: Vec<_> = steps
        .iter()
        .filter_map(|s| match s {
            StepRecord::Turn { turn, .. } if turn.member.as_str().starts_with("judge-") => {
                turn.review_coverage.as_ref()
            }
            _ => None,
        })
        .collect();
    assert_eq!(judge_covs.len(), 2);
    for cov in judge_covs {
        assert_eq!(cov.reviewed_files, vec!["src/a.rs", "src/b.rs"]);
        assert_eq!(cov.generated_files, vec![".sqlx/query-1.json"]);
    }

    let pr = service
        .land_pr(&run, PrLandRequest { draft: false }, Owner)
        .await?;
    let (_, body) = github.pr_text(pr.number).ok_or("PR body missing")?;
    assert!(
        body.contains("### Blind council")
            && body.contains("2/2 hand-written file(s) reviewed (complete)")
            && body.contains(".sqlx/query-1.json")
            && !body.contains("Incomplete Blind Council Review")
            && !body.contains("Inherited baseline failures")
    );
    service.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pr_summary_flags_incomplete_council_coverage_and_unreviewed_files() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, home) = repo_with_origin(tmp.path())?;
    let github = Arc::new(MockGithubClient::new());
    let service = mock_service(
        &home,
        two_file_mock(false, true, false),
        Arc::clone(&github),
    )
    .await?;
    let run = register_and_launch(&service, &repo, true, "pr-cov-inc", Rigour::Standard, None)
        .await?
        .run_id;
    let snap = wait_snapshot(&service, &run, |s| s.state == RunState::Paused)
        .await?
        .snapshot;
    let card = snap
        .decisions
        .iter()
        .find(|d| d.kind == DecisionKind::CouncilEscalation)
        .ok_or("expected CouncilEscalation card")?;
    assert!(card.body.contains("src/b.rs"));

    service
        .resolve_decision(
            &run,
            &card.id,
            ResolveDecisionRequest {
                approved: true,
                choice: Some("Waive Blind Council".to_owned()),
                note: Some("owner accepts partial review".to_owned()),
                ..ResolveDecisionRequest::default()
            },
            Owner,
        )
        .await?;
    assert_eq!(
        service.engine().wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    let pr = service
        .land_pr(&run, PrLandRequest { draft: false }, Owner)
        .await?;
    let (_, body) = github.pr_text(pr.number).ok_or("PR body missing")?;
    assert!(
        body.contains("Incomplete Blind Council Review")
            && body.contains("1/2 hand-written file(s) reviewed — **unreviewed**: `src/b.rs`")
    );
    service.shutdown().await;
    Ok(())
}

async fn spawn_swappable_hub(
    service: Arc<AppService>,
) -> Res<(String, Arc<RwLock<Router>>, tokio::task::JoinHandle<()>)> {
    let slot = Arc::new(RwLock::new(build_router(service)));
    let slot_ref = Arc::clone(&slot);
    let proxy = Router::new().fallback(any(move |req: Request<Body>| {
        let slot = Arc::clone(&slot_ref);
        async move {
            let router = slot.read().await.clone();
            router.oneshot(req).await.unwrap_or_else(|e| match e {})
        }
    }));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, proxy).await;
    });
    Ok((url, slot, server))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cross_slice_token_reload_compact_mcp_and_steps_run_state() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, home) = repo_with_origin(tmp.path())?;
    let github = Arc::new(MockGithubClient::new());
    let service1 = Arc::new(
        mock_service(
            &home,
            two_file_mock(false, false, false),
            Arc::clone(&github),
        )
        .await?,
    );
    let token1 = service1.hub_token().to_owned();
    let (url, router_slot, server) = spawn_swappable_hub(Arc::clone(&service1)).await?;

    let client = HubHttpClient::connect_for_home(&url, &home)
        .await?
        .ok_or("connect_for_home failed")?;
    let target = HubMcpTarget::Http(client);

    // Owner-only hub-mcp guard: agent cannot register a repo.
    let reg_err = mcp_call(
        &target,
        "register_repo",
        json!({ "path": repo.to_string_lossy() }),
    )
    .await
    .err()
    .ok_or("expected owner-only rejection for register_repo over hub-mcp")?;
    assert!(reg_err.to_lowercase().contains("owner"), "{reg_err}");

    let reg = service1
        .register_repo(
            RegisterRepoRequest {
                path: repo.to_string_lossy().into_owned(),
                name: None,
            },
            Owner,
        )
        .await?;
    let long_goal = format!("Deliver cross-slice integration {}", "x".repeat(300));
    let run = service1
        .launch_run(
            LaunchRunRequest {
                repo_id: reg.id,
                title: "cross-slice".to_owned(),
                goal: long_goal,
                rigour: Rigour::Standard,
                max_cost_usd: None,
                opt_in_flags: BTreeSet::new(),
                models: None,
            },
            Owner,
        )
        .await?
        .run_id;
    assert_eq!(
        service1.engine().wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    // Compact list_runs & run_snapshot + inspect_steps run_state before Hub restart.
    let runs = mcp_call(&target, "list_runs", json!({ "compact": true })).await?;
    let run_entry = &runs["runs"][0];
    let preview = run_entry["goal_preview"].as_str().ok_or("goal_preview")?;
    assert!(preview.chars().count() <= 240 && preview.ends_with('…'));
    assert!(run_entry.get("goal").is_none());
    assert!(run_entry["unreported_cost_turns"].as_u64().unwrap_or(0) > 0);

    let snap = mcp_call(
        &target,
        "run_snapshot",
        json!({ "run_id": run.as_str(), "compact": true }),
    )
    .await?;
    assert_eq!(snap["state"], "completed");
    assert!(snap["unreported_cost_turns"].as_u64().unwrap_or(0) > 0);
    assert!(snap.get("messages").is_none() && snap.get("turn_usage").is_none());
    assert!(
        snap["members"].as_array().is_some_and(
            |ms| !ms.is_empty() && ms.iter().all(|m| m["last_activity_at"].is_string())
        )
    );

    let steps = mcp_call(&target, "inspect_steps", json!({ "run_id": run.as_str() })).await?;
    assert_eq!(steps["run_state"], "completed");
    assert!(steps["steps"].as_array().is_some_and(|s| !s.is_empty()));

    // Simulate Hub restart on the same hub_home (rotates hub.token on disk and in AppService).
    service1.shutdown().await;
    drop(service1);
    let service2 = Arc::new(mock_service(&home, two_file_mock(false, false, false), github).await?);
    assert_ne!(service2.hub_token(), token1);
    *router_slot.write().await = build_router(Arc::clone(&service2));

    // Existing HubHttpClient recovers from HTTP 401 via hub.token reload without reconnecting.
    let snap2 = mcp_call(
        &target,
        "run_snapshot",
        json!({ "run_id": run.as_str(), "compact": true }),
    )
    .await?;
    assert_eq!(snap2["state"], "completed");
    assert!(snap2["unreported_cost_turns"].as_u64().unwrap_or(0) > 0);

    let steps2 = mcp_call(&target, "inspect_steps", json!({ "run_id": run.as_str() })).await?;
    assert_eq!(steps2["run_state"], "completed");

    service2.shutdown().await;
    server.abort();
    Ok(())
}
