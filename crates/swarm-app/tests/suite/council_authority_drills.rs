//! Real-path drills for council escalation owner-only choices (`Grant One More Fix Round`,
//! `Re-run Judges`, `Re-run Judge`, `Reassign & Re-run`, `Proceed Without Judge`, `Waive Blind
//! Council`), Web UI decision payloads, and read-side budget notices (`cost_ceiling_note`,
//! `budget_notice`).

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use swarm_core::controls::Actor;

use swarm_app::{
    AppService, HubMcpTarget, LaunchRunRequest, RegisterRepoRequest, ResolveDecisionRequest,
};
use swarm_checks::ProjectCheckRegistry;
use swarm_core::gates::DecisionKind;
use swarm_core::ids::RunId;
use swarm_core::ports::{DriverKind, TurnRequest};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics, VerifierLens};
use swarm_drivers::MockDriverExecutor;
use swarm_engine::EngineOptions;
use swarm_github::MockGithubClient;

use crate::common::{Res, git};

const WAIT: Duration = Duration::from_secs(30);

async fn wait_state(service: &AppService, run_id: &RunId, want: RunState) -> Res<()> {
    let start = Instant::now();
    loop {
        let state = service.run_snapshot(run_id).await?.snapshot.state;
        if state == want {
            return Ok(());
        }
        assert!(
            start.elapsed() < WAIT,
            "expected {want:?}, stuck in {state:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn init_repo(repo: &Path) -> Res<()> {
    std::fs::create_dir_all(repo)?;
    git(repo, &["init", "-q", "-b", "main"])?;
    for (k, v) in [
        ("user.name", "Owner"),
        ("user.email", "owner@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        git(repo, &["config", k, v])?;
    }
    std::fs::write(repo.join(".swarm.toml"), "[project]\njigs = [\"sh\"]\n")?;
    std::fs::create_dir_all(repo.join(".swarm/jigs/sh"))?;
    let jig_path = repo.join(".swarm/jigs/sh/check");
    std::fs::write(&jig_path, "#!/bin/sh\nexit 0\n")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&jig_path, std::fs::Permissions::from_mode(0o755))?;
    }
    std::fs::write(repo.join("src_base.txt"), "base\n")?;
    git(repo, &["add", "-A"])?;
    git(repo, &["commit", "-q", "-m", "initial"])?;
    Ok(())
}

/// Real-path Seam 2 + Seam 10 drill: surviving-findings council escalation refuses agent
/// resolution for every new option (`Grant One More Fix Round`, `Re-run Judges`,
/// `Waive Blind Council`, reject), accepts the Web UI's exact JSON payload from the owner,
/// and surfaces `cost_ceiling_note` and `budget_notice` consistently.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn council_escalation_new_choices_are_owner_only_and_read_side_notices_agree() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("repo");
    init_repo(&repo)?;

    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home)?;
    let cfg = home.join("owner-config.toml");
    std::fs::write(
        &cfg,
        "[sandbox]\nmode = \"off\"\n\n\
         [budget]\nmax_council_fix_rounds = 0\n\n\
         [models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\n\n\
         [models.roles.verifier]\ndriver = \"claude_cli\"\nprovider = \"antigravity\"\nmodel = \"gemini-pro\"\n",
    )?;
    let judge_round = Arc::new(AtomicUsize::new(0));
    let jr = Arc::clone(&judge_round);
    let driver = Arc::new(MockDriverExecutor::with_handler(
        move |req: &TurnRequest| {
            let ws = Path::new(&req.workspace_path);
            match (req.role, req.lens) {
                (RoleId::Coordinator, _) => Ok(MockDriverExecutor::completed(
                    "c",
                    r#"{"tickets":[{"id":"t1","title":"T1","goal":"g","owned_paths":["src/**"]}]}"#,
                    UsageMetrics::default(),
                )),
                (RoleId::Verifier, Some(VerifierLens::PlanReview)) => {
                    Ok(MockDriverExecutor::completed(
                        "pr",
                        r#"{"verdict":"approve"}"#,
                        UsageMetrics::default(),
                    ))
                }
                (RoleId::Builder, _) => {
                    std::fs::create_dir_all(ws.join("src")).ok();
                    std::fs::write(
                        ws.join("src/a.rs"),
                        format!("pub fn v() -> i32 {{ {} }}\n", jr.load(Ordering::SeqCst)),
                    )
                    .ok();
                    Ok(MockDriverExecutor::completed(
                        "b",
                        r#"{"summary":"built"}"#,
                        UsageMetrics::default(),
                    ))
                }
                (RoleId::Verifier, Some(VerifierLens::DiffReview)) => {
                    Ok(MockDriverExecutor::completed(
                        "dr",
                        r#"{"approved":true,"summary":"ok","reviewed_files":["src/a.rs"]}"#,
                        UsageMetrics::default(),
                    ))
                }
                (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => {
                    let first = jr.fetch_add(1, Ordering::SeqCst) == 0;
                    let body = if first {
                        r#"{"findings":[{"severity":"P1","file_path":"src/a.rs","summary":"needs fix"}],"reviewed_files":["src/a.rs"]}"#
                    } else {
                        r#"{"findings":[],"reviewed_files":["src/a.rs"]}"#
                    };
                    Ok(MockDriverExecutor::completed(
                        "j",
                        body,
                        UsageMetrics::default(),
                    ))
                }
                (RoleId::Verifier, Some(VerifierLens::TraceAudit)) => {
                    Ok(MockDriverExecutor::completed(
                        "a",
                        r#"{"verdicts":[{"finding_id":1,"verdict":"confirmed","note":"real"}]}"#,
                        UsageMetrics::default(),
                    ))
                }
                _ => Ok(MockDriverExecutor::completed(
                    "x",
                    "{}",
                    UsageMetrics::default(),
                )),
            }
        },
    ));
    let mut opts = EngineOptions::new(&home);
    opts.global_config_path = Some(cfg);
    opts.available_drivers = Some(vec![DriverKind::ClaudeCli]);
    opts.mcp_bridge_command = Some(vec!["/bin/false".to_owned()]);
    let service = Arc::new(
        AppService::open(
            opts,
            driver,
            ProjectCheckRegistry::new(),
            Arc::new(MockGithubClient::new()) as _,
        )
        .await?,
    );
    let reg = service
        .register_repo(
            RegisterRepoRequest {
                path: repo.to_string_lossy().into_owned(),
                name: None,
            },
            Actor::Owner,
        )
        .await?;
    let launched = service
        .launch_run(
            LaunchRunRequest {
                repo_id: reg.id,
                title: "council-seam2".to_owned(),
                goal: "test council escalation".to_owned(),
                rigour: Rigour::Standard,
                max_cost_usd: None,
                opt_in_flags: std::collections::BTreeSet::new(),
            },
            Actor::Owner,
        )
        .await?;
    assert!(launched.cost_ceiling_note.is_some());
    let run = launched.run_id;
    wait_state(&service, &run, RunState::Paused).await?;
    let snap = service.run_snapshot(&run).await?;
    assert!(
        snap.budget_notice
            .as_deref()
            .is_some_and(|n| n.contains("no cost ceiling"))
    );
    let card = snap
        .snapshot
        .pending_card()
        .cloned()
        .ok_or("missing council escalation card")?;
    assert_eq!(card.kind, DecisionKind::CouncilEscalation);
    assert!(card.options.iter().any(|o| o == "Grant One More Fix Round"));
    assert!(card.options.iter().any(|o| o == "Re-run Judges"));

    let mcp = HubMcpTarget::Local(Arc::clone(&service));
    for (approved, choice) in [
        (true, Some("Grant One More Fix Round")),
        (true, Some("Re-run Judges")),
        (true, Some("Waive Blind Council")),
        (false, Some("Cancel Run")),
    ] {
        let err = mcp
            .resolve_decision(
                &run,
                &card.id,
                ResolveDecisionRequest {
                    approved,
                    choice: choice.map(str::to_owned),
                    ..ResolveDecisionRequest::default()
                },
                Actor::Agent,
            )
            .await
            .err()
            .ok_or("agent must be refused on CouncilEscalation")?;
        assert!(err.to_string().contains("owner"), "{choice:?}: {err}");
    }
    service
        .resolve_decision(
            &run,
            &card.id,
            ResolveDecisionRequest {
                approved: true,
                choice: Some("Grant One More Fix Round".to_owned()),
                ..ResolveDecisionRequest::default()
            },
            Actor::Owner,
        )
        .await?;
    wait_state(&service, &run, RunState::Completed).await?;
    service.shutdown().await;
    Ok(())
}

/// Real-path Seam 2 + Seam 10 drill for incomplete-coverage council escalation: agent is
/// refused on every choice (`Re-run Judge`, `Reassign & Re-run`, `Proceed Without Judge`,
/// `Waive Blind Council`, reject), and the owner resolves via `Proceed Without Judge` with
/// explicit `drop_judge` (the exact payload `ui/src/Decisions.tsx` sends).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn incomplete_coverage_escalation_refuses_agent_and_accepts_owner_drop_judge_payload()
-> Res<()> {
    use swarm_core::ids::MemberName;

    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("repo");
    init_repo(&repo)?;

    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home)?;
    let cfg = home.join("owner-config.toml");
    std::fs::write(
        &cfg,
        "[sandbox]\nmode = \"off\"\n\n\
         [models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\n\n\
         [models.roles.verifier]\ndriver = \"claude_cli\"\nprovider = \"antigravity\"\nmodel = \"gemini-pro\"\n",
    )?;
    let driver = Arc::new(MockDriverExecutor::with_handler(
        move |req: &TurnRequest| {
            let ws = Path::new(&req.workspace_path);
            match (req.role, req.lens) {
                (RoleId::Coordinator, _) => Ok(MockDriverExecutor::completed(
                    "c",
                    r#"{"tickets":[{"id":"t1","title":"T1","goal":"g","owned_paths":["src/**"]}]}"#,
                    UsageMetrics::default(),
                )),
                (RoleId::Verifier, Some(VerifierLens::PlanReview)) => {
                    Ok(MockDriverExecutor::completed(
                        "pr",
                        r#"{"verdict":"approve"}"#,
                        UsageMetrics::default(),
                    ))
                }
                (RoleId::Builder, _) => {
                    std::fs::create_dir_all(ws.join("src")).ok();
                    std::fs::write(ws.join("src/a.rs"), "pub fn a() -> i32 { 1 }\n").ok();
                    Ok(MockDriverExecutor::completed(
                        "b",
                        r#"{"summary":"built"}"#,
                        UsageMetrics::default(),
                    ))
                }
                (RoleId::Verifier, Some(VerifierLens::DiffReview)) => {
                    Ok(MockDriverExecutor::completed(
                        "dr",
                        r#"{"approved":true,"summary":"ok","reviewed_files":["src/a.rs"]}"#,
                        UsageMetrics::default(),
                    ))
                }
                (RoleId::Verifier, Some(VerifierLens::BlindJudge))
                    if req.member.as_str() == "judge-1-1" =>
                {
                    // Always omits src/a.rs -> incomplete coverage after follow-ups.
                    Ok(MockDriverExecutor::completed(
                        "j1",
                        r#"{"findings":[],"reviewed_files":[]}"#,
                        UsageMetrics::default(),
                    ))
                }
                (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => {
                    Ok(MockDriverExecutor::completed(
                        "j2",
                        r#"{"findings":[],"reviewed_files":["src/a.rs"]}"#,
                        UsageMetrics::default(),
                    ))
                }
                _ => Ok(MockDriverExecutor::completed(
                    "x",
                    "{}",
                    UsageMetrics::default(),
                )),
            }
        },
    ));
    let mut opts = EngineOptions::new(&home);
    opts.global_config_path = Some(cfg);
    opts.available_drivers = Some(vec![DriverKind::ClaudeCli]);
    opts.mcp_bridge_command = Some(vec!["/bin/false".to_owned()]);
    let service = Arc::new(
        AppService::open(
            opts,
            driver,
            ProjectCheckRegistry::new(),
            Arc::new(MockGithubClient::new()) as _,
        )
        .await?,
    );
    let reg = service
        .register_repo(
            RegisterRepoRequest {
                path: repo.to_string_lossy().into_owned(),
                name: None,
            },
            Actor::Owner,
        )
        .await?;
    let run = service
        .launch_run(
            LaunchRunRequest {
                repo_id: reg.id,
                title: "incomplete-seam2".to_owned(),
                goal: "test incomplete coverage".to_owned(),
                rigour: Rigour::Standard,
                max_cost_usd: None,
                opt_in_flags: std::collections::BTreeSet::new(),
            },
            Actor::Owner,
        )
        .await?
        .run_id;
    wait_state(&service, &run, RunState::Paused).await?;
    let card = service
        .run_snapshot(&run)
        .await?
        .snapshot
        .pending_card()
        .cloned()
        .ok_or("missing incomplete coverage card")?;
    assert_eq!(card.kind, DecisionKind::CouncilEscalation);
    assert!(card.options.iter().any(|o| o == "Re-run Judge"));
    assert!(card.options.iter().any(|o| o == "Reassign & Re-run"));
    assert!(card.options.iter().any(|o| o == "Proceed Without Judge"));

    let mcp = HubMcpTarget::Local(Arc::clone(&service));
    for (approved, choice) in [
        (true, Some("Re-run Judge")),
        (true, Some("Reassign & Re-run")),
        (true, Some("Proceed Without Judge")),
        (true, Some("Waive Blind Council")),
        (false, Some("Cancel Run")),
    ] {
        let err = mcp
            .resolve_decision(
                &run,
                &card.id,
                ResolveDecisionRequest {
                    approved,
                    choice: choice.map(str::to_owned),
                    ..ResolveDecisionRequest::default()
                },
                Actor::Agent,
            )
            .await
            .err()
            .ok_or("agent must be refused on incomplete-coverage card")?;
        assert!(err.to_string().contains("owner"), "{choice:?}: {err}");
    }
    service
        .resolve_decision(
            &run,
            &card.id,
            ResolveDecisionRequest {
                approved: true,
                choice: Some("Proceed Without Judge".to_owned()),
                drop_judge: Some(MemberName::parse("judge-1-1")?),
                ..ResolveDecisionRequest::default()
            },
            Actor::Owner,
        )
        .await?;
    wait_state(&service, &run, RunState::Completed).await?;
    service.shutdown().await;
    Ok(())
}
