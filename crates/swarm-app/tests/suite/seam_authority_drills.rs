//! Real-path Hub/AppService integration drills for Seam 10 (centralized agent authority across
//! all three pieces in `hub_target.rs`), Seam 4 (inherited baseline failure in `inspect_steps`
//! and PR summary), and Seam 9 (read-side DTO fields across snapshot, steps, and PR body).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use swarm_core::controls::Actor;

use serde_json::{Value, json};
use swarm_app::{
    AppService, HubMcpTarget, LaunchRunRequest, PrLandRequest, ReassignModelRequest,
    RegisterRepoRequest, ResolveDecisionRequest, StepRecord, UpdateRepoRequest,
    handle_hub_mcp_message,
};
use swarm_checks::ProjectCheckRegistry;
use swarm_core::baseline::{BASELINE_PROCEED_CHOICE, BASELINE_RED_GATE_ID, BaselineState};
use swarm_core::controls::ModelTarget;
use swarm_core::gates::{DecisionKind, ProofKind};
use swarm_core::ids::RunId;
use swarm_core::ports::{DriverKind, TurnRequest};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics, VerifierLens};
use swarm_drivers::recovery::RecoveryPolicy;
use swarm_drivers::{DriverError, MockDriverExecutor};
use swarm_engine::EngineOptions;
use swarm_github::MockGithubClient;

use crate::common::{Res, WAIT, git, write};

fn repo_with_red_baseline(tmp: &Path) -> Res<(PathBuf, PathBuf)> {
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
    write(&repo, ".swarm.toml", "[project]\njigs = [\"python\"]\n")?;
    write(&repo, "pyproject.toml", "[project]\nname = \"demo\"\n")?;
    write(&repo, "legacy.py", "import os\n")?;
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

async fn mcp_call(t: &HubMcpTarget, name: &str, args: Value) -> Result<Value, String> {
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

/// Seam 10 + Seam 4 + Seam 9:
/// - `hub_target.rs` refuses an agent over `hub-mcp` on EVERY owner-only action across all
///   three pieces: approving `baseline_red`, passing `Proceed with Known Failures` (even with
///   `approved: false`), `waive`, `proceed_without_judge`, `override_family_rule`, and calling
///   `rerun_step` or `reassign_model` while `baseline_red` is open.
/// - Once the human owner approves `Proceed with Known Failures`, the run completes with
///   inherited baseline failures reflected in `run_snapshot`, `inspect_steps`, and the landed
///   PR body alongside unified `### Blind council` coverage.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hub_target_refuses_every_owner_action_and_inherited_baseline_reaches_steps_and_pr()
-> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, home) = repo_with_red_baseline(tmp.path())?;
    let cfg = "[sandbox]\nmode = \"off\"\n\n\
[models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\n\n\
[models.roles.verifier]\ndriver = \"acp\"\nprovider = \"antigravity\"\nmodel = \"gemini-pro\"\n";
    write(&home, "owner-config.toml", cfg)?;

    let mock = Arc::new(MockDriverExecutor::with_handler(
        move |req: &TurnRequest| {
            let ws = Path::new(&req.workspace_path);
            match (req.role, req.lens) {
                (RoleId::Coordinator, _) => Ok(MockDriverExecutor::completed(
                    "s-coord",
                    &json!({
                        "tickets": [{
                            "id": "t1",
                            "title": "Add feature",
                            "goal": "write src/feat.rs",
                            "owned_paths": ["src/**"],
                            "acceptance_scenarios": ["src/feat.rs exists"],
                        }]
                    })
                    .to_string(),
                    UsageMetrics::default(),
                )),
                (RoleId::Verifier, Some(VerifierLens::PlanReview)) => {
                    Ok(MockDriverExecutor::completed(
                        "s-plan",
                        r#"{"verdict":"approve"}"#,
                        UsageMetrics::default(),
                    ))
                }
                (RoleId::Builder, _) => {
                    write(ws, "src/feat.rs", "pub fn feat() -> u32 { 42 }\n")
                        .map_err(|e| DriverError::Protocol(e.to_string()))?;
                    Ok(MockDriverExecutor::completed(
                        "s-build",
                        r#"{"summary":"added feat"}"#,
                        UsageMetrics::default(),
                    ))
                }
                (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => {
                    Ok(MockDriverExecutor::completed(
                        "s-judge",
                        r#"{"findings":[],"reviewed_files":["src/feat.rs"]}"#,
                        UsageMetrics::default(),
                    ))
                }
                _ => Ok(MockDriverExecutor::completed(
                    "s-other",
                    r#"{"approved":true,"summary":"ok","reviewed_files":["src/feat.rs"]}"#,
                    UsageMetrics::default(),
                )),
            }
        },
    ));

    let github = Arc::new(MockGithubClient::new());
    let mut opts = EngineOptions::new(&home);
    opts.global_config_path = Some(home.join("owner-config.toml"));
    opts.available_drivers = Some(vec![DriverKind::ClaudeCli, DriverKind::Acp]);
    opts.check_timeout = Duration::from_secs(60);
    opts.recovery = RecoveryPolicy {
        retry_backoff: Duration::from_millis(5),
        rate_limit_backoff: Duration::from_millis(5),
        max_rate_limit_retries: 1,
    };
    opts.mcp_bridge_command = Some(vec!["/bin/false".to_owned()]);
    let service = Arc::new(
        AppService::open(
            opts,
            mock,
            ProjectCheckRegistry::new(),
            Arc::clone(&github) as _,
        )
        .await?,
    );
    let repo_entry = service
        .register_repo(
            RegisterRepoRequest {
                path: repo.to_string_lossy().into_owned(),
                name: None,
            },
            Actor::Owner,
        )
        .await?;
    service
        .update_repo(
            &repo_entry.id,
            UpdateRepoRequest {
                github_enabled: Some(true),
                default_base_branch: None,
            },
            Actor::Owner,
        )
        .await?;
    let run = service
        .launch_run(
            LaunchRunRequest {
                repo_id: repo_entry.id,
                title: "seam-10".to_owned(),
                goal: "add feat".to_owned(),
                rigour: Rigour::Standard,
                max_cost_usd: None,
                opt_in_flags: BTreeSet::new(),
            },
            Actor::Owner,
        )
        .await?
        .run_id;

    wait_state(&service, &run, RunState::Paused).await?;
    let paused = service.run_snapshot(&run).await?;
    let card = paused
        .snapshot
        .pending_card()
        .ok_or("missing baseline_red card")?
        .clone();
    assert_eq!(card.kind, DecisionKind::EnvironmentFault);
    assert_eq!(card.gate_id.as_deref(), Some(BASELINE_RED_GATE_ID));

    let target = HubMcpTarget::Local(Arc::clone(&service));
    // Every single owner-only action across A, B, C must be refused by hub_target.rs.
    let agent_attempts: Vec<(&str, &str, Value)> = vec![
        (
            "approve baseline_red card",
            "resolve_decision",
            json!({ "run_id": run.as_str(), "card_id": card.id.as_str(), "approved": true }),
        ),
        (
            "proceed with known failures (even approved=false)",
            "resolve_decision",
            json!({
                "run_id": run.as_str(),
                "card_id": card.id.as_str(),
                "approved": false,
                "choice": BASELINE_PROCEED_CHOICE
            }),
        ),
        (
            "waive choice",
            "resolve_decision",
            json!({
                "run_id": run.as_str(),
                "card_id": card.id.as_str(),
                "approved": false,
                "choice": "waive"
            }),
        ),
        (
            "proceed_without_judge choice",
            "resolve_decision",
            json!({
                "run_id": run.as_str(),
                "card_id": card.id.as_str(),
                "approved": false,
                "choice": "proceed_without_judge"
            }),
        ),
        (
            "rerun_step while baseline_red open",
            "rerun_step",
            json!({ "run_id": run.as_str(), "step_id": "proof-1" }),
        ),
        (
            "reassign_model while baseline_red open",
            "reassign_model",
            json!({
                "run_id": run.as_str(),
                "role": "builder",
                "provider": "google",
                "model": "gemini-pro"
            }),
        ),
    ];
    for (label, tool, args) in agent_attempts {
        let err = mcp_call(&target, tool, args)
            .await
            .err()
            .ok_or_else(|| format!("agent should be refused for: {label}"))?;
        assert!(
            err.contains("owner") || err.contains("human"),
            "{label} refusal should state owner-only: {err}"
        );
    }
    // hub-mcp does not even expose override_family_rule on reassign_model, AND hub_target
    // enforces the owner-only rule directly on reassign_model_as_agent.
    let err = mcp_call(
        &target,
        "reassign_model",
        json!({
            "run_id": run.as_str(),
            "role": "verifier",
            "provider": "anthropic",
            "model": "claude-sonnet",
            "override_family_rule": true
        }),
    )
    .await
    .err()
    .ok_or("mcp reassign_model must reject unknown override_family_rule")?;
    assert!(err.contains("override_family_rule"), "{err}");
    let err = target
        .reassign_model(
            &run,
            ReassignModelRequest {
                target: ModelTarget::Role(RoleId::Verifier),
                driver: Some(DriverKind::ClaudeCli),
                provider: "anthropic".to_owned(),
                model: "claude-sonnet".to_owned(),
                override_family_rule: true,
                reason: None,
                actor: None,
            },
            Actor::Agent,
        )
        .await
        .err()
        .ok_or("reassign_model_as_agent must refuse override_family_rule")?;
    assert!(err.to_string().contains("owner-only"), "{err}");

    // Human owner approves Proceed with Known Failures -> run completes cleanly.
    service
        .resolve_decision(
            &run,
            &card.id,
            ResolveDecisionRequest {
                approved: true,
                choice: Some(BASELINE_PROCEED_CHOICE.to_owned()),
                ..ResolveDecisionRequest::default()
            },
            Actor::Owner,
        )
        .await?;
    wait_state(&service, &run, RunState::Completed).await?;

    // Verify read-side DTOs (snapshot, steps, PR body).
    let done = service.run_snapshot(&run).await?;
    assert!(matches!(
        done.snapshot.baseline,
        BaselineState::Proceeded { .. }
    ));
    let steps = service.inspect_steps(&run, None).await?;
    let inherited_step = steps
        .steps
        .iter()
        .find_map(|s| match s {
            StepRecord::Proof { proof, .. }
                if proof.kind == ProofKind::FullCheck && proof.inherited_from_baseline =>
            {
                Some(proof)
            }
            _ => None,
        })
        .ok_or("inspect_steps must return inherited_from_baseline=true proof")?;
    assert!(
        inherited_step.env_keys.iter().any(|k| k == "PATH"),
        "expected PATH in env_keys: {:?}",
        inherited_step.env_keys
    );
    assert!(
        steps.steps.iter().any(|s| matches!(
            s,
            StepRecord::Turn { turn, .. } if turn.review_coverage.is_some()
        )),
        "inspect_steps must carry review_coverage on judge turns"
    );

    let pr = service
        .land_pr(&run, PrLandRequest { draft: false }, Actor::Owner)
        .await?;
    let (_, body) = github.pr_text(pr.number).ok_or("missing PR body")?;
    assert!(
        body.contains("### Inherited baseline failures") && body.contains("python"),
        "PR body must state inherited baseline failures:\n{body}"
    );
    assert!(
        body.contains("### Blind council")
            && body.contains("1/1 hand-written file(s) reviewed (complete)"),
        "PR body must include unified Blind council section:\n{body}"
    );
    service.shutdown().await;
    Ok(())
}
