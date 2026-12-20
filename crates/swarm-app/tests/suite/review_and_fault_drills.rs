//! End-to-end Hub/AppService drills for step-record + PR summary council coverage (complete
//! and incomplete) and text-then-quota provider error quoting on step records and fault cards.

use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(unix)]
use std::time::Duration;

use swarm_app::{AppService, PrLandRequest, ResolveDecisionRequest, StepRecord};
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

#[cfg(unix)]
use crate::common::executable;
use crate::common::{
    Res, WAIT, base_engine_opts, git, init_git_repo, register_and_launch, wait_snapshot, write,
};

fn repo_with_origin(tmp: &Path) -> Res<(PathBuf, PathBuf)> {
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

fn two_file_mock(with_sqlx: bool, incomplete_j1: bool) -> Arc<MockDriverExecutor> {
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
                write(ws, "src/b.rs", "pub fn b() -> u8 { 2 }\n")
                    .map_err(|e| DriverError::Protocol(e.to_string()))?;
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
    ))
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
    let service = mock_service(&home, two_file_mock(true, false), Arc::clone(&github)).await?;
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
    let service = mock_service(&home, two_file_mock(false, true), Arc::clone(&github)).await?;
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
