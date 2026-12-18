//! End-to-end Hub/AppService drills for Part 1 (step-record coverage + PR summary coverage, both
//! complete and incomplete) and Part 2b (text-then-quota turn carrying the provider's error
//! message on both the step record and the `EnvironmentFault` decision card).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use swarm_core::controls::Actor::Owner;

use swarm_app::{
    AppQueryResult, AppService, LaunchRunRequest, PrLandRequest, RegisterRepoRequest,
    ResolveDecisionRequest, StepRecord, UpdateRepoRequest,
};
use swarm_checks::ProjectCheckRegistry;
use swarm_core::gates::DecisionKind;
use swarm_core::ids::RunId;
use swarm_core::ports::{AppQuery, DriverKind, TurnRequest, TurnStatus};
use swarm_core::scheduler::{PauseReason, RunState};
use swarm_core::types::{Rigour, RoleId, UsageMetrics, VerifierLens};
use swarm_drivers::recovery::RecoveryPolicy;
use swarm_drivers::{DriverError, LiveDriverExecutor, MockDriverExecutor};
use swarm_engine::EngineOptions;
use swarm_github::MockGithubClient;

use crate::common::{Res, WAIT, git, write};

/// Creates a git repo with a bare `origin` remote (so `land_pr` can push) and a passing jig.
fn repo_with_origin(tmp: &Path) -> Res<(PathBuf, PathBuf)> {
    let origin = tmp.join("origin.git");
    let repo = tmp.join("repo");
    let home = tmp.join("hub");
    std::fs::create_dir_all(&origin)?;
    std::fs::create_dir_all(&repo)?;
    std::fs::create_dir_all(&home)?;
    git(&origin, &["init", "--bare", "-q"])?;
    git(&repo, &["init", "-q", "-b", "main"])?;
    for (k, v) in [
        ("user.name", "Owner"),
        ("user.email", "owner@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        git(&repo, &["config", k, v])?;
    }
    git(
        &repo,
        &["remote", "add", "origin", &origin.to_string_lossy()],
    )?;
    write(&repo, ".swarm.toml", "[project]\njigs = [\"sh\"]\n")?;
    write(&repo, ".swarm/jigs/sh/check", "#!/bin/sh\nexit 0\n")?;
    write(&repo, "src/base.txt", "base\n")?;
    git(&repo, &["add", "-A"])?;
    git(&repo, &["commit", "-q", "-m", "initial"])?;
    git(&repo, &["push", "-q", "-u", "origin", "main"])?;
    Ok((repo, home))
}

async fn wait_state(service: &AppService, run_id: &RunId, want: RunState) -> Res<()> {
    let start = Instant::now();
    loop {
        let snap = service.run_snapshot(run_id).await?;
        if snap.snapshot.state == want {
            return Ok(());
        }
        if start.elapsed() > WAIT {
            return Err(format!(
                "timed out waiting for {want:?}; got {:?}",
                snap.snapshot.state
            )
            .into());
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

async fn inspect_steps(
    service: &AppService,
    run_id: &RunId,
    step_id: Option<String>,
) -> Res<Vec<StepRecord>> {
    match service
        .query(AppQuery::InspectSteps {
            run_id: run_id.clone(),
            step_id,
        })
        .await?
    {
        AppQueryResult::Steps(resp) => Ok(resp.steps),
        other => Err(format!("unexpected query result: {other:?}").into()),
    }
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

async fn mock_service(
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
    let mut opts = EngineOptions::new(home);
    opts.global_config_path = Some(home.join("owner-config.toml"));
    opts.available_drivers = Some(vec![DriverKind::ClaudeCli]);
    opts.turn_timeout = Duration::from_secs(60);
    opts.check_timeout = Duration::from_secs(60);
    opts.recovery = RecoveryPolicy {
        retry_backoff: Duration::from_millis(5),
        rate_limit_backoff: Duration::from_millis(5),
        max_rate_limit_retries: 1,
    };
    opts.spec_test_command = Some(vec!["true".to_owned()]);
    opts.mcp_bridge_command = Some(vec!["/bin/false".to_owned()]);
    Ok(AppService::open(opts, mock, ProjectCheckRegistry::new(), github).await?)
}

#[cfg(unix)]
async fn live_service(home: &Path, agent: &Path) -> Res<AppService> {
    write(
        home,
        "owner-config.toml",
        &format!(
            "[sandbox]\nmode = \"off\"\n\n\
             [models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\ncommand = [\"/bin/sh\", \"{}\"]\n",
            agent.display()
        ),
    )?;
    let mut opts = EngineOptions::new(home);
    opts.global_config_path = Some(home.join("owner-config.toml"));
    opts.available_drivers = Some(vec![DriverKind::ClaudeCli]);
    opts.turn_timeout = Duration::from_secs(30);
    opts.check_timeout = Duration::from_secs(30);
    opts.recovery = RecoveryPolicy {
        retry_backoff: Duration::from_millis(5),
        rate_limit_backoff: Duration::from_millis(5),
        max_rate_limit_retries: 0,
    };
    opts.spec_test_command = Some(vec!["true".to_owned()]);
    opts.mcp_bridge_command = Some(vec!["/bin/false".to_owned()]);
    Ok(AppService::open(
        opts,
        Arc::new(LiveDriverExecutor::default()),
        ProjectCheckRegistry::new(),
        Arc::new(MockGithubClient::new()),
    )
    .await?)
}

/// Part 2b real-path drill: a live stand-in CLI emits earlier assistant text and then hits a
/// provider quota error. Both the `turn-N` step record (`error_message` + `final_text`) and the
/// `EnvironmentFault` decision card quote the provider's real quota message alongside the partial
/// reply.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn text_then_quota_turn_quotes_provider_error_on_step_record_and_fault_card() -> Res<()> {
    use std::os::unix::fs::PermissionsExt;
    let _ = swarm_sandbox::platform::login_shell_path();
    let tmp = tempfile::tempdir()?;
    let (repo, home) = repo_with_origin(tmp.path())?;
    let agent = tmp.path().join("quota-agent.sh");
    let quota_msg = "Claude AI usage limit reached|1700000000";
    let partial_reply = "Already started editing src/t1.txt before hitting the cap.";
    std::fs::write(
        &agent,
        format!(
            r#"#!/bin/sh
cat >/dev/null
printf '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"{partial_reply}"}}]}}}}\n'
printf '{{"type":"result","subtype":"error_during_execution","is_error":true,"result":"{quota_msg}","session_id":"sess-q1"}}\n'
"#
        ),
    )?;
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755))?;
    let service = live_service(&home, &agent).await?;

    let reg = service
        .register_repo(
            RegisterRepoRequest {
                path: repo.to_string_lossy().into_owned(),
                name: None,
            },
            Owner,
        )
        .await?;
    let launch_req = LaunchRunRequest {
        repo_id: reg.id,
        title: "quota-quote".to_owned(),
        goal: "hit quota after text".to_owned(),
        rigour: Rigour::Fast,
        max_cost_usd: None,
        opt_in_flags: BTreeSet::new(),
    };
    let launched = service.launch_run(launch_req, Owner).await?;
    wait_state(&service, &launched.run_id, RunState::Paused).await?;

    let snap = service.run_snapshot(&launched.run_id).await?;
    assert_eq!(
        snap.snapshot.pause_reason,
        Some(PauseReason::EnvironmentFault)
    );
    let card = snap
        .snapshot
        .decisions
        .iter()
        .find(|d| d.kind == DecisionKind::EnvironmentFault)
        .ok_or("expected EnvironmentFault decision card")?;
    assert!(
        card.body.contains(quota_msg),
        "card missing provider error: {}",
        card.body
    );
    assert!(
        card.body.contains(partial_reply),
        "card missing partial text: {}",
        card.body
    );

    let steps = inspect_steps(&service, &launched.run_id, None).await?;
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
            .contains(quota_msg),
        "step summary missing error_message: {summary_err:?}"
    );
    let detail = inspect_steps(&service, &launched.run_id, Some(step_id)).await?;
    let StepRecord::Turn { turn, .. } = detail.first().ok_or("missing turn detail")? else {
        return Err("expected turn detail".into());
    };
    assert_eq!(turn.final_text, partial_reply);
    assert!(
        turn.error_message
            .as_deref()
            .unwrap_or_default()
            .contains(quota_msg),
        "step detail missing error_message: {:?}",
        turn.error_message
    );
    service.shutdown().await;
    Ok(())
}

/// Part 1 real-path drill: `InspectSteps` reports per-judge coverage and `land_pr` writes the
/// blind council coverage section and excluded generated files into the PR summary.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pr_summary_and_steps_show_complete_council_coverage_and_excluded_generated_files()
-> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, home) = repo_with_origin(tmp.path())?;
    let mock = Arc::new(MockDriverExecutor::with_handler(
        move |req: &TurnRequest| {
            let ws = Path::new(&req.workspace_path);
            let text = match (req.role, req.lens) {
                (RoleId::Coordinator, _) => serde_json::json!({
                    "tickets": [{
                        "id": "t1",
                        "title": "Code + sqlx cache",
                        "goal": "write source and sqlx",
                        "owned_paths": ["src/**", ".sqlx/**"],
                        "acceptance_scenarios": ["works"],
                    }]
                })
                .to_string(),
                (RoleId::Builder, _) => {
                    write(ws, ".sqlx/query-1.json", "{\"query\":\"select 1\"}\n")
                        .map_err(|e| DriverError::Protocol(e.to_string()))?;
                    write(ws, "src/a.rs", "pub fn a() -> u8 { 1 }\n")
                        .map_err(|e| DriverError::Protocol(e.to_string()))?;
                    write(ws, "src/b.rs", "pub fn b() -> u8 { 2 }\n")
                        .map_err(|e| DriverError::Protocol(e.to_string()))?;
                    r#"{"summary":"done"}"#.to_owned()
                }
                (RoleId::Verifier, Some(VerifierLens::PlanReview)) => {
                    r#"{"verdict":"approve"}"#.to_owned()
                }
                (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => serde_json::json!({
                    "findings": [],
                    "reviewed_files": manifest_files(&req.prompt),
                })
                .to_string(),
                _ => r#"{"approved":true,"summary":"ok"}"#.to_owned(),
            };
            Ok(MockDriverExecutor::completed(
                &format!("s-{}", req.member),
                &text,
                UsageMetrics::default(),
            ))
        },
    ));
    let github = Arc::new(MockGithubClient::new());
    let service = mock_service(&home, mock, Arc::clone(&github)).await?;
    let reg = service
        .register_repo(
            RegisterRepoRequest {
                path: repo.to_string_lossy().into_owned(),
                name: None,
            },
            Owner,
        )
        .await?;
    service
        .update_repo(
            &reg.id,
            UpdateRepoRequest {
                default_base_branch: None,
                github_enabled: Some(true),
            },
            Owner,
        )
        .await?;
    let launched = service
        .launch_run(
            LaunchRunRequest {
                repo_id: reg.id,
                title: "pr-cov-complete".to_owned(),
                goal: "complete coverage PR summary".to_owned(),
                rigour: Rigour::Standard,
                max_cost_usd: None,
                opt_in_flags: BTreeSet::new(),
            },
            Owner,
        )
        .await?;
    assert_eq!(
        service
            .engine()
            .wait_for_run(&launched.run_id, WAIT)
            .await?,
        RunState::Completed
    );

    let steps = inspect_steps(&service, &launched.run_id, None).await?;
    let judge_covs: Vec<_> = steps
        .iter()
        .filter_map(|s| match s {
            StepRecord::Turn { turn, .. } if turn.member.as_str().starts_with("judge-") => {
                turn.review_coverage.as_ref()
            }
            _ => None,
        })
        .collect();
    assert_eq!(judge_covs.len(), 2, "expected coverage on both judge steps");
    for cov in judge_covs {
        assert_eq!(cov.reviewed_files, vec!["src/a.rs", "src/b.rs"]);
        assert_eq!(cov.files_to_review, vec!["src/a.rs", "src/b.rs"]);
        assert_eq!(cov.generated_files, vec![".sqlx/query-1.json"]);
    }

    let pr = service
        .land_pr(&launched.run_id, PrLandRequest { draft: false }, Owner)
        .await?;
    let (_, body) = github.pr_text(pr.number).ok_or("PR body missing")?;
    assert!(body.contains("### Blind council"), "{body}");
    assert!(
        body.contains("2/2 hand-written file(s) reviewed (complete)"),
        "{body}"
    );
    assert!(body.contains(".sqlx/query-1.json"), "{body}");
    assert!(!body.contains("Incomplete Blind Council Review"), "{body}");
    service.shutdown().await;
    Ok(())
}

/// Part 1 real-path drill: when a blind judge leaves a hand-written file unreviewed and the owner
/// waives the resulting `CouncilEscalation` card, the PR summary explicitly flags the incomplete
/// blind council review and names every unreviewed hand-written file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pr_summary_flags_incomplete_council_coverage_and_unreviewed_files() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, home) = repo_with_origin(tmp.path())?;
    let mock = Arc::new(MockDriverExecutor::with_handler(
        move |req: &TurnRequest| {
            let ws = Path::new(&req.workspace_path);
            let text = match (req.role, req.lens) {
                (RoleId::Coordinator, _) => serde_json::json!({
                    "tickets": [{
                        "id": "t1",
                        "title": "Two files",
                        "goal": "write a and b",
                        "owned_paths": ["src/**"],
                        "acceptance_scenarios": ["works"],
                    }]
                })
                .to_string(),
                (RoleId::Builder, _) => {
                    write(ws, "src/a.rs", "pub fn a() -> u8 { 1 }\n")
                        .map_err(|e| DriverError::Protocol(e.to_string()))?;
                    write(ws, "src/b.rs", "pub fn b() -> u8 { 2 }\n")
                        .map_err(|e| DriverError::Protocol(e.to_string()))?;
                    r#"{"summary":"done"}"#.to_owned()
                }
                (RoleId::Verifier, Some(VerifierLens::PlanReview)) => {
                    r#"{"verdict":"approve"}"#.to_owned()
                }
                (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => {
                    let reviewed = if req.member.as_str() == "judge-1-1" {
                        vec!["src/a.rs".to_owned()]
                    } else {
                        manifest_files(&req.prompt)
                    };
                    serde_json::json!({"findings": [], "reviewed_files": reviewed}).to_string()
                }
                _ => r#"{"approved":true,"summary":"ok"}"#.to_owned(),
            };
            Ok(MockDriverExecutor::completed(
                &format!("s-{}", req.member),
                &text,
                UsageMetrics::default(),
            ))
        },
    ));
    let github = Arc::new(MockGithubClient::new());
    let service = mock_service(&home, mock, Arc::clone(&github)).await?;
    let reg = service
        .register_repo(
            RegisterRepoRequest {
                path: repo.to_string_lossy().into_owned(),
                name: None,
            },
            Owner,
        )
        .await?;
    let update_req = UpdateRepoRequest {
        default_base_branch: None,
        github_enabled: Some(true),
    };
    service.update_repo(&reg.id, update_req, Owner).await?;
    let launch_req = LaunchRunRequest {
        repo_id: reg.id,
        title: "pr-cov-incomplete".to_owned(),
        goal: "incomplete coverage PR summary".to_owned(),
        rigour: Rigour::Standard,
        max_cost_usd: None,
        opt_in_flags: BTreeSet::new(),
    };
    let launched = service.launch_run(launch_req, Owner).await?;
    wait_state(&service, &launched.run_id, RunState::Paused).await?;

    let snap = service.run_snapshot(&launched.run_id).await?;
    let card = snap
        .snapshot
        .decisions
        .iter()
        .find(|d| d.kind == DecisionKind::CouncilEscalation)
        .ok_or("expected CouncilEscalation card")?;
    assert!(card.body.contains("src/b.rs"), "{}", card.body);

    let waive_req = ResolveDecisionRequest {
        approved: true,
        choice: Some("Waive Blind Council".to_owned()),
        note: Some("owner accepts partial review for drill".to_owned()),
        ..ResolveDecisionRequest::default()
    };
    service
        .resolve_decision(&launched.run_id, &card.id, waive_req, Owner)
        .await?;
    assert_eq!(
        service
            .engine()
            .wait_for_run(&launched.run_id, WAIT)
            .await?,
        RunState::Completed
    );

    let pr = service
        .land_pr(&launched.run_id, PrLandRequest { draft: false }, Owner)
        .await?;
    let (_, body) = github.pr_text(pr.number).ok_or("PR body missing")?;
    assert!(body.contains("Incomplete Blind Council Review"), "{body}");
    assert!(body.contains("### Blind council"), "{body}");
    assert!(
        body.contains("1/2 hand-written file(s) reviewed — **unreviewed**: `src/b.rs`"),
        "{body}"
    );
    service.shutdown().await;
    Ok(())
}
