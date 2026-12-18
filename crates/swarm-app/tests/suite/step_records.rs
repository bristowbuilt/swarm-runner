//! Step records, driven through the real check runner and engine: a final check that fails
//! with a known marker keeps its output where the coordinator, the owner's gate card, the
//! blind judge and the `InspectSteps` query can all see it, also after the Hub reopens.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use swarm_core::controls::Actor;

use swarm_app::{
    AppQueryResult, AppService, LaunchRunRequest, RegisterRepoRequest, ResolveDecisionRequest,
    StepRecord,
};
use swarm_checks::ProjectCheckRegistry;
use swarm_core::gates::ProofKind;
use swarm_core::ids::RunId;
use swarm_core::ports::{AppQuery, DriverKind, TurnOutcome, TurnRequest, TurnStatus};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics, VerifierLens};
use swarm_drivers::recovery::RecoveryPolicy;
use swarm_drivers::{DriverError, MockDriverExecutor};
use swarm_engine::EngineOptions;
use swarm_github::MockGithubClient;

use crate::common::{Res, WAIT, git, write};

const MARKER: &str = "error: no such command: `sqlx` (MARKER-7f3a)";

/// Green on untouched base; fails in full mode once builder writes `src/t1.txt`.
fn jig() -> String {
    format!(
        "#!/bin/sh\nif [ \"$SWARM_CHECK_MODE\" = \"full\" ] && [ -f src/t1.txt ]; then\n  \
         echo 'compiling...'\n  echo '{MARKER}' >&2\n  exit 1\nfi\nexit 0\n"
    )
}

fn respond(req: &TurnRequest) -> Result<TurnOutcome, DriverError> {
    let text = match (req.role, req.lens) {
        (RoleId::Coordinator, _) if req.prompt.contains("final_check_failed") => {
            r#"{"action":"request_gate_override","gate_id":"full_check_on_head","reason":"tool missing on host"}"#.to_owned()
        }
        (RoleId::Coordinator, _) => {
            r#"{"tickets":[{"id":"t1","title":"Ticket t1","goal":"build t1","owned_paths":["src/t1.*"]}]}"#.to_owned()
        }
        (RoleId::Builder, _) => {
            let file = Path::new(&req.workspace_path).join("src/t1.txt");
            std::fs::write(file, "done\n").map_err(|e| DriverError::Protocol(e.to_string()))?;
            r#"{"summary":"built"}"#.to_owned()
        }
        (RoleId::Verifier, Some(VerifierLens::PlanReview)) => r#"{"verdict":"approve"}"#.to_owned(),
        (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => {
            r#"{"findings":[],"reviewed_files":["src/t1.txt"]}"#.to_owned()
        }
        _ => r#"{"approved":true,"summary":"ok","reviewed_files":["src/t1.txt"]}"#.to_owned(),
    };
    let usage = UsageMetrics {
        input_tokens: 10,
        ..UsageMetrics::default()
    };
    let session = format!("sess-{}", req.member);
    Ok(MockDriverExecutor::completed(&session, &text, usage))
}

/// A repo whose jig fails in full mode, and a Hub home with one model family.
fn fixture(tmp: &Path) -> Res<(PathBuf, PathBuf)> {
    let (repo, home) = (tmp.join("repo"), tmp.join("hub"));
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
    write(&repo, ".swarm/jigs/sh/check", &jig())?;
    write(&repo, "src/base.txt", "base\n")?;
    git(&repo, &["add", "-A"])?;
    git(&repo, &["commit", "-q", "-m", "initial"])?;
    write(
        &home,
        "owner-config.toml",
        "[sandbox]\nmode = \"off\"\n\n[models.default]\ndriver = \"claude_cli\"\n\
         provider = \"anthropic\"\nmodel = \"claude-sonnet\"\n",
    )?;
    Ok((repo, home))
}

async fn open(home: &Path, mock: &Arc<MockDriverExecutor>) -> Res<AppService> {
    let mut opts = EngineOptions::new(home);
    opts.global_config_path = Some(home.join("owner-config.toml"));
    opts.available_drivers = Some(vec![DriverKind::ClaudeCli]);
    opts.check_timeout = Duration::from_secs(60);
    opts.recovery = RecoveryPolicy {
        retry_backoff: Duration::from_millis(5),
        rate_limit_backoff: Duration::from_millis(5),
        max_rate_limit_retries: 1,
    };
    opts.mcp_bridge_command = Some(vec!["/bin/false".to_owned()]);
    let github = Arc::new(MockGithubClient::new());
    Ok(AppService::open(
        opts,
        Arc::clone(mock) as _,
        ProjectCheckRegistry::new(),
        github,
    )
    .await?)
}

async fn wait_for(service: &AppService, run: &RunId, want: RunState) -> Res<()> {
    let start = Instant::now();
    while service.run_snapshot(run).await?.snapshot.state != want {
        if start.elapsed() > WAIT {
            return Err(format!("run never reached {want:?}").into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

/// The full record of `run`'s latest failed full check, through `AppQuery::InspectSteps`.
async fn failed_full_check(service: &AppService, run: &RunId) -> Res<StepRecord> {
    let list = AppQuery::InspectSteps {
        run_id: run.clone(),
        step_id: None,
    };
    let AppQueryResult::Steps(listed) = service.query(list).await? else {
        return Err("not a steps result".into());
    };
    let id = listed
        .steps
        .iter()
        .rev()
        .find_map(|s| match s {
            StepRecord::Proof { id, proof } if proof.kind == ProofKind::FullCheck => {
                (!proof.passed).then(|| id.clone())
            }
            _ => None,
        })
        .ok_or("no failed full check step")?;
    let one = AppQuery::InspectSteps {
        run_id: run.clone(),
        step_id: Some(id),
    };
    let AppQueryResult::Steps(mut found) = service.query(one).await? else {
        return Err("not a steps result".into());
    };
    found.steps.pop().ok_or_else(|| "step not found".into())
}

async fn launch(service: &AppService, repo: &Path) -> Res<RunId> {
    let path = repo.to_string_lossy().into_owned();
    let repo_id = service
        .register_repo(RegisterRepoRequest { path, name: None }, Actor::Owner)
        .await?
        .id;
    let launch = LaunchRunRequest {
        repo_id,
        title: "drill".to_owned(),
        goal: "build t1".to_owned(),
        rigour: Rigour::Standard,
        max_cost_usd: None,
        opt_in_flags: BTreeSet::new(),
    };
    Ok(service.launch_run(launch, Actor::Owner).await?.run_id)
}

fn output_of(step: &StepRecord) -> &str {
    match step {
        StepRecord::Proof { proof, .. } => proof.output.as_deref().unwrap_or(""),
        StepRecord::Turn { turn, .. } => &turn.final_text,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_check_keeps_its_output_for_everyone_who_acts_on_it() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, home) = fixture(tmp.path())?;
    let mock = Arc::new(MockDriverExecutor::with_handler(respond));
    let service = open(&home, &mock).await?;
    let run = launch(&service, &repo).await?;
    wait_for(&service, &run, RunState::Paused).await?;

    // The coordinator's exception carries the real error, not just "failed (exit 1)".
    let exception = mock
        .requests()
        .into_iter()
        .find(|r| r.role == RoleId::Coordinator && r.prompt.contains("final_check_failed"))
        .ok_or("coordinator never woke")?;
    assert!(exception.prompt.contains(MARKER), "{}", exception.prompt);
    // So does the owner's gate card.
    let snap = service.run_snapshot(&run).await?.snapshot;
    let card = snap.decisions.last().ok_or("no gate card")?;
    assert_eq!(card.gate_id.as_deref(), Some("full_check_on_head"));
    assert!(card.body.contains(MARKER), "{}", card.body);
    // And the step record, through the query every surface uses.
    let step = failed_full_check(&service, &run).await?;
    assert!(output_of(&step).contains(MARKER), "{step:?}");

    let approve = ResolveDecisionRequest {
        approved: true,
        choice: Some("Approve & Resume".to_owned()),
        ..ResolveDecisionRequest::default()
    };
    service
        .resolve_decision(&run, &card.id, approve, Actor::Owner)
        .await?;
    wait_for(&service, &run, RunState::Completed).await?;
    let judge = mock
        .requests()
        .into_iter()
        .find(|r| r.lens == Some(VerifierLens::BlindJudge))
        .ok_or("no blind judge turn")?;
    assert!(
        judge
            .prompt
            .contains("`full_check` FAILED, waived by owner decision"),
        "{}",
        judge.prompt
    );
    service.shutdown().await;
    drop(service);

    // The record survives closing and reopening the Hub's stores.
    let reopened = open(&home, &mock).await?;
    let step = failed_full_check(&reopened, &run).await?;
    assert!(output_of(&step).contains(MARKER), "{step:?}");
    reopened.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_timed_out_turn_records_its_usage_role_and_text() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, home) = fixture(tmp.path())?;
    let mock = Arc::new(MockDriverExecutor::with_handler(|req| {
        if req.role != RoleId::Coordinator {
            return respond(req);
        }
        Ok(TurnOutcome {
            session_id: Some("sess-coordinator".to_owned()),
            final_text: "planning half done".to_owned(),
            status: TurnStatus::TimedOut,
            usage: UsageMetrics {
                input_tokens: 77,
                cost_usd: Some(0.3),
                ..UsageMetrics::default()
            },
            error: None,
        })
    }));
    let service = open(&home, &mock).await?;
    let run = launch(&service, &repo).await?;
    let start = Instant::now();
    let turn = loop {
        let query = AppQuery::InspectSteps {
            run_id: run.clone(),
            step_id: Some("turn-1".to_owned()),
        };
        if let Ok(AppQueryResult::Steps(mut found)) = service.query(query).await
            && let Some(StepRecord::Turn { turn, .. }) = found.steps.pop()
        {
            break turn;
        }
        if start.elapsed() > WAIT {
            return Err("no turn recorded".into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(turn.outcome, TurnStatus::TimedOut);
    assert_eq!(turn.role, Some(RoleId::Coordinator));
    assert_eq!(turn.usage.input_tokens, 77);
    assert_eq!(turn.usage.cost_usd, Some(0.3));
    assert_eq!(turn.final_text, "planning half done");
    service.shutdown().await;
    Ok(())
}

/// Real-app drill (Cause group 2 item 3): a turn that times out before any driver attempt
/// starts still records a real `turn-N` row in `turn_usage` so the step id named on the
/// environment-fault card resolves through `AppQuery::InspectSteps`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pre_attempt_turn_timeout_records_real_step_resolvable_by_inspect_steps() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, home) = fixture(tmp.path())?;
    // Passing jig so the run reaches BlindCouncil where `judge_turn_timeout = 0` triggers a
    // pre-attempt timeout (`budget_exhausted(spec, "", Duration::ZERO)`).
    write(&repo, ".swarm/jigs/sh/check", "#!/bin/sh\nexit 0\n")?;
    git(&repo, &["add", "-A"])?;
    git(&repo, &["commit", "-q", "-m", "green jig"])?;
    let mock = Arc::new(MockDriverExecutor::with_handler(respond));
    let mut opts = EngineOptions::new(&home);
    opts.global_config_path = Some(home.join("owner-config.toml"));
    opts.available_drivers = Some(vec![DriverKind::ClaudeCli]);
    opts.check_timeout = Duration::from_secs(60);
    opts.judge_turn_timeout = Duration::ZERO;
    opts.recovery = RecoveryPolicy {
        retry_backoff: Duration::from_millis(5),
        rate_limit_backoff: Duration::from_millis(5),
        max_rate_limit_retries: 0,
    };
    opts.mcp_bridge_command = Some(vec!["/bin/false".to_owned()]);
    let service = AppService::open(
        opts,
        Arc::clone(&mock) as _,
        ProjectCheckRegistry::new(),
        Arc::new(MockGithubClient::new()),
    )
    .await?;
    let run = launch(&service, &repo).await?;
    wait_for(&service, &run, RunState::Paused).await?;
    let snap = service.run_snapshot(&run).await?.snapshot;
    let card = snap.pending_card().ok_or("expected timeout card")?;
    assert_eq!(card.reruns.len(), 1);
    let step = &card.reruns[0].step;
    assert!(
        step.strip_prefix("turn-")
            .and_then(|n| n.parse::<i64>().ok())
            .is_some(),
        "card step must be a real numeric turn-N id, not synthesized: {step}"
    );
    let AppQueryResult::Steps(found) = service
        .query(AppQuery::InspectSteps {
            run_id: run.clone(),
            step_id: Some(step.clone()),
        })
        .await?
    else {
        return Err("expected Steps result".into());
    };
    assert_eq!(found.steps.len(), 1);
    let StepRecord::Turn { id, turn } = &found.steps[0] else {
        return Err(format!("expected Turn step record, got {:?}", found.steps[0]).into());
    };
    assert_eq!(id, step);
    assert_eq!(turn.outcome, TurnStatus::TimedOut);
    service.shutdown().await;
    Ok(())
}
