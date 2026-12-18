//! Step records, driven through the real check runner and engine: a failed check keeps its
//! output across coordinator/card/judge/`InspectSteps`/restart, timed-out turns keep usage and
//! partial text, and pre-attempt timeouts still record a resolvable `turn-N` row.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use swarm_app::{AppService, ResolveDecisionRequest, StepRecord};
use swarm_checks::ProjectCheckRegistry;
use swarm_core::controls::Actor;
use swarm_core::gates::ProofKind;
use swarm_core::ids::RunId;
use swarm_core::ports::{DriverKind, TurnOutcome, TurnRequest, TurnStatus};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics, VerifierLens};
use swarm_drivers::{DriverError, MockDriverExecutor};
use swarm_github::MockGithubClient;

use crate::common::{
    Res, WAIT, base_engine_opts, git, init_git_repo, register_and_launch, wait_snapshot, write,
};

const MARKER: &str = "error: no such command: `sqlx` (MARKER-7f3a)";

fn respond(req: &TurnRequest) -> Result<TurnOutcome, DriverError> {
    let text = match (req.role, req.lens) {
        (RoleId::Coordinator, _) if req.prompt.contains("final_check_failed") => {
            r#"{"action":"request_gate_override","gate_id":"full_check_on_head","reason":"tool missing on host"}"#
        }
        (RoleId::Coordinator, _) => {
            r#"{"tickets":[{"id":"t1","title":"Ticket t1","goal":"build t1","owned_paths":["src/t1.*"]}]}"#
        }
        (RoleId::Builder, _) => {
            std::fs::write(Path::new(&req.workspace_path).join("src/t1.txt"), "done\n")
                .map_err(|e| DriverError::Protocol(e.to_string()))?;
            r#"{"summary":"built"}"#
        }
        (RoleId::Verifier, Some(VerifierLens::PlanReview)) => r#"{"verdict":"approve"}"#,
        (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => {
            r#"{"findings":[],"reviewed_files":["src/t1.txt"]}"#
        }
        _ => r#"{"approved":true,"summary":"ok","reviewed_files":["src/t1.txt"]}"#,
    };
    let usage = UsageMetrics {
        input_tokens: 10,
        ..UsageMetrics::default()
    };
    Ok(MockDriverExecutor::completed(
        &format!("sess-{}", req.member),
        text,
        usage,
    ))
}

fn fixture(tmp: &Path, failing_jig: bool) -> Res<(PathBuf, PathBuf)> {
    let (repo, home) = (tmp.join("repo"), tmp.join("hub"));
    init_git_repo(&repo, None)?;
    write(&repo, ".swarm.toml", "[project]\njigs = [\"sh\"]\n")?;
    let jig = if failing_jig {
        format!(
            "#!/bin/sh\nif [ \"$SWARM_CHECK_MODE\" = \"full\" ] && [ -f src/t1.txt ]; then\n  \
             echo 'compiling...'; echo '{MARKER}' >&2; exit 1\nfi\nexit 0\n"
        )
    } else {
        "#!/bin/sh\nexit 0\n".to_owned()
    };
    write(&repo, ".swarm/jigs/sh/check", &jig)?;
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

async fn open(
    home: &Path,
    mock: &Arc<MockDriverExecutor>,
    tweak: impl FnOnce(&mut swarm_engine::EngineOptions),
) -> Res<AppService> {
    let mut opts = base_engine_opts(home, vec![DriverKind::ClaudeCli]);
    tweak(&mut opts);
    Ok(AppService::open(
        opts,
        Arc::clone(mock) as _,
        ProjectCheckRegistry::new(),
        Arc::new(MockGithubClient::new()),
    )
    .await?)
}

async fn failed_full_check(service: &AppService, run: &RunId) -> Res<StepRecord> {
    let listed = service.inspect_steps(run, None).await?;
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
    let mut found = service.inspect_steps(run, Some(&id)).await?;
    found.steps.pop().ok_or_else(|| "step not found".into())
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
    let (repo, home) = fixture(tmp.path(), true)?;
    let mock = Arc::new(MockDriverExecutor::with_handler(respond));
    let service = open(&home, &mock, |_| {}).await?;
    let run = register_and_launch(&service, &repo, false, "drill", Rigour::Standard, None)
        .await?
        .run_id;
    wait_snapshot(&service, &run, |s| s.state == RunState::Paused).await?;

    let exception = mock
        .requests()
        .into_iter()
        .find(|r| r.role == RoleId::Coordinator && r.prompt.contains("final_check_failed"))
        .ok_or("coordinator never woke")?;
    assert!(exception.prompt.contains(MARKER));
    let snap = service.run_snapshot(&run).await?.snapshot;
    let card = snap.decisions.last().ok_or("no gate card")?;
    assert_eq!(card.gate_id.as_deref(), Some("full_check_on_head"));
    assert!(card.body.contains(MARKER));
    assert!(output_of(&failed_full_check(&service, &run).await?).contains(MARKER));

    service
        .resolve_decision(
            &run,
            &card.id,
            ResolveDecisionRequest {
                approved: true,
                choice: Some("Approve & Resume".to_owned()),
                ..ResolveDecisionRequest::default()
            },
            Actor::Owner,
        )
        .await?;
    wait_snapshot(&service, &run, |s| s.state == RunState::Completed).await?;
    let judge = mock
        .requests()
        .into_iter()
        .find(|r| r.lens == Some(VerifierLens::BlindJudge))
        .ok_or("no blind judge turn")?;
    assert!(
        judge
            .prompt
            .contains("`full_check` FAILED, waived by owner decision")
    );
    service.shutdown().await;
    drop(service);

    let reopened = open(&home, &mock, |_| {}).await?;
    assert!(output_of(&failed_full_check(&reopened, &run).await?).contains(MARKER));
    reopened.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_timed_out_turn_records_its_usage_role_and_text() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, home) = fixture(tmp.path(), true)?;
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
    let service = open(&home, &mock, |_| {}).await?;
    let run = register_and_launch(&service, &repo, false, "drill", Rigour::Standard, None)
        .await?
        .run_id;
    let start = Instant::now();
    let turn = loop {
        if let Ok(mut found) = service.inspect_steps(&run, Some("turn-1")).await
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
    assert_eq!(
        (turn.usage.input_tokens, turn.usage.cost_usd),
        (77, Some(0.3))
    );
    assert_eq!(turn.final_text, "planning half done");
    service.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pre_attempt_turn_timeout_records_real_step_resolvable_by_inspect_steps() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, home) = fixture(tmp.path(), false)?;
    let mock = Arc::new(MockDriverExecutor::with_handler(respond));
    let service = open(&home, &mock, |opts| {
        opts.judge_turn_timeout = Duration::ZERO;
        opts.recovery.max_rate_limit_retries = 0;
    })
    .await?;
    let run = register_and_launch(&service, &repo, false, "drill", Rigour::Standard, None)
        .await?
        .run_id;
    let snap = wait_snapshot(&service, &run, |s| s.state == RunState::Paused)
        .await?
        .snapshot;
    let card = snap.pending_card().ok_or("expected timeout card")?;
    assert_eq!(card.reruns.len(), 1);
    let step = &card.reruns[0].step;
    assert!(
        step.strip_prefix("turn-")
            .and_then(|n| n.parse::<i64>().ok())
            .is_some()
    );
    let found = service.inspect_steps(&run, Some(step)).await?;
    let [StepRecord::Turn { id, turn }] = found.steps.as_slice() else {
        return Err(format!("expected single Turn step, got {:?}", found.steps).into());
    };
    assert_eq!((id, &turn.outcome), (step, &TurnStatus::TimedOut));
    service.shutdown().await;
    Ok(())
}
