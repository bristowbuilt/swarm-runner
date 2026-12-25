//! Run the shipped profile against real scheduler, git and store boundaries.
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use swarm_checks::ProjectCheckRegistry;
use swarm_core::controls::Actor;
use swarm_core::ids::RunId;
use swarm_core::ports::{DriverKind, TurnOutcome, TurnRequest, TurnStatus};
use swarm_core::scheduler::RunState;
use swarm_core::types::{ModelFamily, Rigour, RoleId, VerifierLens};
use swarm_drivers::DriverError;

use crate::common::{Harness, Res, Script, git, respond, spec, write};
use crate::support::{approve_card, batch_diff_files, ok_json, quota, wait_env_card};

const PROFILE: &str = include_str!("../../../../models.example.toml");
const ALL: &[DriverKind] = &[
    DriverKind::ClaudeCli,
    DriverKind::CodexCli,
    DriverKind::Acp,
    DriverKind::PiRpc,
];

async fn launch(
    drivers: &[DriverKind],
    auto: bool,
    rigour: Rigour,
    handler: impl Fn(&TurnRequest) -> Result<TurnOutcome, DriverError> + Send + Sync + 'static,
) -> Res<(Harness, RunId)> {
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |opts| {
        opts.available_drivers = Some(drivers.to_vec());
        opts.recovery.max_rate_limit_retries = 0;
    })
    .await?;
    git(&h.repo, &["config", "core.autocrlf", "false"])?;
    git(&h.repo, &["config", "core.eol", "lf"])?;
    let profile = PROFILE.replace("# auto_failover = true", &format!("auto_failover = {auto}"));
    write(
        &h.home,
        "owner-config.toml",
        &format!("[sandbox]\nmode = \"off\"\n{profile}"),
    )?;
    let run = h
        .engine
        .launch_run(
            spec(&h.repo_entry.id, "profile", "tickets: t1", rigour, None),
            Actor::Owner,
        )
        .await?;
    Ok((h, run))
}

async fn done(h: &Harness, run: &RunId) -> Res<Vec<TurnRequest>> {
    let snap = h
        .wait_until(run, |s| {
            s.state.is_terminal() || s.state == RunState::Paused
        })
        .await?;
    assert_eq!(snap.state, RunState::Completed, "{:?}", snap.pending_card());
    Ok(h.mock.requests())
}

fn blind(req: &TurnRequest) -> bool {
    req.lens == Some(VerifierLens::BlindJudge)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn quota_survives_success_and_pause_but_spawn_stays_local() -> Res<()> {
    for spawn in [false, true] {
        let fault = AtomicUsize::new(0);
        let (h, run) = launch(ALL, true, Rigour::Formal, move |req| {
            if req.lens == Some(VerifierLens::PlanReview) && req.driver == DriverKind::PiRpc {
                if spawn {
                    return Err(DriverError::SpawnFailed("missing".into()));
                }
                return Ok(quota(req));
            }
            if req.role == RoleId::Builder && fault.fetch_add(1, Ordering::SeqCst) < 2 {
                return Ok(TurnOutcome {
                    status: TurnStatus::Failed("stream closed".into()),
                    ..ok_json("interrupted", &serde_json::json!({}))
                });
            }
            respond(req, &Script::default())
        })
        .await?;
        let card = wait_env_card(&h, &run).await?;
        approve_card(&h.engine, &run, &card, Some("Approve & Re-run")).await?;
        let turns = done(&h, &run).await?;
        let builders = h.requests_of(RoleId::Builder);
        assert_eq!(builders.len(), 3);
        assert!(builders.iter().all(|r| r.driver == DriverKind::CodexCli));
        let plan: Vec<_> = turns
            .iter()
            .filter(|r| r.lens == Some(VerifierLens::PlanReview))
            .collect();
        assert_eq!(plan.len(), 2);
        assert_ne!(plan[1].driver, DriverKind::PiRpc);
        assert_ne!(plan[1].driver, DriverKind::Acp);
        assert!(plan[1].session_id.is_none());
        for lens in [VerifierLens::SpecReview, VerifierLens::DiffReview] {
            let review = turns
                .iter()
                .find(|r| r.lens == Some(lens))
                .ok_or("missing review")?;
            assert_eq!(review.driver == DriverKind::PiRpc, spawn);
        }
        assert_eq!(h.engine.snapshot(&run).await?.healthy_families.len(), 4);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disabled_failover_and_no_spare_pause_without_dropping_seats() -> Res<()> {
    for auto in [false, true] {
        let drivers = if auto { &ALL[..3] } else { ALL };
        let first = AtomicBool::new(true);
        let (h, run) = launch(drivers, auto, Rigour::Standard, move |req| {
            if blind(req)
                && req.driver == DriverKind::ClaudeCli
                && first.swap(false, Ordering::SeqCst)
            {
                return Ok(quota(req));
            }
            respond(req, &Script::default())
        })
        .await?;
        let card = wait_env_card(&h, &run).await?;
        assert!(card.title.contains("quota"));
        let snap = h.engine.snapshot(&run).await?;
        let round = snap.council.ok_or("no round")?;
        assert_eq!(round.expected_judges.len(), 3);
        assert!(
            round
                .expected_judges
                .iter()
                .any(|(_, f)| *f == ModelFamily::Claude)
        );
        assert!(
            !h.mock
                .requests()
                .iter()
                .any(|r| blind(r) && r.driver == DriverKind::PiRpc)
        );
        approve_card(&h.engine, &run, &card, Some("Approve & Re-run")).await?;
        done(&h, &run).await?;
        assert_eq!(
            h.mock
                .requests()
                .iter()
                .filter(|r| blind(r) && r.driver == DriverKind::ClaudeCli)
                .count(),
            2
        );
        h.engine.shutdown().await;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn same_family_retry_keeps_seat_and_opens_fresh_session() -> Res<()> {
    let (h, run) = launch(ALL, true, Rigour::Standard, |req| {
        if blind(req) && req.model == "gemini-4-neon-high" {
            return Ok(quota(req));
        }
        respond(req, &Script::default())
    })
    .await?;
    let turns = done(&h, &run).await?;
    let gemini: Vec<_> = turns
        .iter()
        .filter(|r| blind(r) && r.driver == DriverKind::Acp)
        .collect();
    assert_eq!(gemini.len(), 2);
    assert_eq!(gemini[0].member, gemini[1].member);
    assert_eq!(gemini[1].model, "gemini-4-neon-medium");
    assert!(gemini[1].session_id.is_none());
    assert!(
        !turns
            .iter()
            .any(|r| blind(r) && r.driver == DriverKind::PiRpc)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_judges_cannot_both_claim_deepseek() -> Res<()> {
    let (h, run) = launch(ALL, true, Rigour::Standard, |req| {
        if blind(req) && matches!(req.driver, DriverKind::ClaudeCli | DriverKind::CodexCli) {
            return Ok(quota(req));
        }
        respond(req, &Script::default())
    })
    .await?;
    wait_env_card(&h, &run).await?;
    let seats = h
        .engine
        .snapshot(&run)
        .await?
        .council
        .ok_or("no council")?
        .expected_judges;
    let families: BTreeSet<_> = seats.into_iter().map(|(_, f)| f).collect();
    assert_eq!(families.len(), 3);
    assert!(families.contains(&ModelFamily::DeepSeek));
    assert!(h.mock.requests().iter().filter(|r|blind(r)&&matches!(r.driver,DriverKind::ClaudeCli|DriverKind::CodexCli)).count()>=2);
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rotation_restarts_coverage_and_discards_partial_findings() -> Res<()> {
    let first = AtomicBool::new(true);
    let (h, run) = launch(ALL, true, Rigour::Standard, move |req| {
        if blind(req) && req.driver == DriverKind::ClaudeCli {
            if !first.swap(false, Ordering::SeqCst) {
                return Ok(quota(req));
            }
            return Ok(ok_json(
                "old",
                &serde_json::json!({
                    "findings":[{"severity":"P1","file_path":"src/t1.txt","summary":"obsolete"}],
                    "reviewed_files":["src/t1.txt"]
                }),
            ));
        }
        respond(req, &Script::default())
    })
    .await?;
    let turns = done(&h, &run).await?;
    let old: Vec<_> = turns
        .iter()
        .filter(|r| blind(r) && r.driver == DriverKind::ClaudeCli)
        .collect();
    assert_eq!(old.len(), 2);
    let new = turns
        .iter()
        .find(|r| blind(r) && r.driver == DriverKind::PiRpc)
        .ok_or("no spare")?;
    assert_eq!(new.member, old[0].member);
    assert!(new.session_id.is_none());
    assert_ne!(
        batch_diff_files(&old[1].prompt),
        batch_diff_files(&old[0].prompt)
    );
    assert_eq!(
        batch_diff_files(&new.prompt),
        batch_diff_files(&old[0].prompt)
    );
    assert!(
        !turns
            .iter()
            .any(|r| r.lens == Some(VerifierLens::TraceAudit))
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn example_routes_kickoff_and_every_lens_with_and_without_pi() -> Res<()> {
    for drivers in [ALL, &ALL[..3]] {
        let (h,run)=launch(drivers,false,Rigour::Formal,|req|{
            if blind(req)&&req.member.as_str()=="judge-1-2" {
                return Ok(ok_json("p1",&serde_json::json!({
                    "findings":[{"severity":"P1","file_path":"src/fix.txt","summary":"missing fix"}],
                    "reviewed_files":batch_diff_files(&req.prompt)
                })))
            }
            respond(req,&Script::default())
        }).await?;
        let turns = done(&h, &run).await?;
        assert!(turns.iter().all(|r| drivers.contains(&r.driver)));
        let kickoff = turns.first().ok_or("no kickoff")?;
        assert_eq!(kickoff.role, RoleId::Coordinator);
        assert_eq!(kickoff.model, "gemini-4-neon-high");
        assert!(kickoff.sandbox.read_only);
        assert!(
            turns
                .iter()
                .any(|r| r.role == RoleId::SpecAuthor && r.model == "gemini-4-neon-high")
        );
        assert!(
            turns
                .iter()
                .any(|r| r.role == RoleId::Builder && r.model == "gpt-6.3-astra")
        );
        for lens in [
            VerifierLens::PlanReview,
            VerifierLens::SpecReview,
            VerifierLens::DiffReview,
        ] {
            let req = turns
                .iter()
                .find(|r| r.lens == Some(lens))
                .ok_or("missing lens")?;
            if drivers.contains(&DriverKind::PiRpc) {
                assert_eq!(req.driver, DriverKind::PiRpc);
            }
            let author = if lens == VerifierLens::DiffReview {
                DriverKind::CodexCli
            } else {
                DriverKind::Acp
            };
            assert_ne!(req.driver, author);
        }
        assert!(
            turns
                .iter()
                .any(|r| r.lens == Some(VerifierLens::TraceAudit) && r.model == "claude-opus-5-6")
        );
        for d in &ALL[..3] {
            assert!(turns.iter().any(|r| blind(r) && r.driver == *d));
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exhausted_auditor_rotates_next_round_and_duplicate_stall_escalates() -> Res<()> {
    use swarm_core::council::AuditVerdict;
    let (h, run) = launch(ALL, true, Rigour::Formal, |req| {
        if blind(req) && req.driver == DriverKind::CodexCli {
            return Ok(ok_json(
                "p1",
                &serde_json::json!({
                    "findings":[
                        {"severity":"P1","file_path":"src/fix.txt","summary":"missing fix"},
                        {"severity":"P1","file_path":"src/fix.txt","summary":"same issue"}
                    ],
                    "reviewed_files":batch_diff_files(&req.prompt)
                }),
            ));
        }
        if req.lens == Some(VerifierLens::TraceAudit) {
            if req.driver == DriverKind::ClaudeCli {
                return Ok(quota(req));
            }
            return Ok(ok_json(
                "trace",
                &serde_json::json!({"verdicts":[
                    {"finding_id":1,"verdict":"confirmed","note":"traced"},
                    {"finding_id":2,"verdict":"duplicate","duplicate_of":1}
                ]}),
            ));
        }
        if req.member.as_str().starts_with("fix-") {
            write(
                std::path::Path::new(&req.workspace_path),
                "src/fix.txt",
                &format!("{}\n", req.member),
            )
            .map_err(crate::support::io_err)?;
            return Ok(ok_json("fix", &serde_json::json!({"summary":"fix"})));
        }
        respond(req, &Script::default())
    })
    .await?;
    let snap = h
        .wait_until(&run, |s| {
            s.state.is_terminal() || s.state == RunState::Paused
        })
        .await?;
    let card = snap.pending_card().ok_or("no escalation")?;
    assert!(card.body.contains("oscillation"), "{card:?}");
    assert_eq!(snap.completed_council_fix_rounds, 2);
    let round = snap.council.ok_or("no round")?;
    assert!(
        round
            .findings
            .iter()
            .any(|f| f.audit_verdict == Some(AuditVerdict::Duplicate))
    );
    let turns = h.mock.requests();
    assert!(
        turns
            .iter()
            .any(|r| blind(r) && r.driver == DriverKind::PiRpc)
    );
    let audits: Vec<_> = turns
        .iter()
        .filter(|r| r.lens == Some(VerifierLens::TraceAudit))
        .collect();
    assert_eq!(audits.len(), 4);
    assert_eq!(audits[0].driver, DriverKind::ClaudeCli);
    assert!(
        audits[1..]
            .iter()
            .all(|r| r.driver != DriverKind::ClaudeCli && r.driver != DriverKind::CodexCli)
    );
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn approved_retry_restores_only_faulted_model_across_followups() -> Res<()> {
    let attempts = AtomicUsize::new(0);
    let (h, run) = launch(&ALL[..3], true, Rigour::Standard, move |req| {
        if blind(req) && req.driver == DriverKind::Acp {
            match attempts.fetch_add(1, Ordering::SeqCst) {
                0 | 1 => return Ok(quota(req)),
                2 => {
                    return Ok(ok_json(
                        "partial",
                        &serde_json::json!({
                            "findings":[], "reviewed_files":["src/t1.txt"]
                        }),
                    ));
                }
                _ => {}
            }
        }
        respond(req, &Script::default())
    })
    .await?;
    let card = wait_env_card(&h, &run).await?;
    approve_card(&h.engine, &run, &card, Some("Approve & Re-run")).await?;
    let turns = done(&h, &run).await?;
    let models: Vec<_> = turns
        .iter()
        .filter(|r| blind(r) && r.driver == DriverKind::Acp)
        .map(|r| r.model.as_str())
        .collect();
    assert_eq!(
        models,
        [
            "gemini-4-neon-high",
            "gemini-4-neon-medium",
            "gemini-4-neon-medium",
            "gemini-4-neon-medium"
        ]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blocked_judge_has_reassignable_quota_turn() -> Res<()> {
    let (h, run) = launch(&ALL[..3], true, Rigour::Standard, |req| {
        if blind(req) && req.model == "gpt-6.3-astra" {
            return Err(DriverError::SpawnFailed("missing".into()));
        }
        if req.lens == Some(VerifierLens::PlanReview) && req.driver == DriverKind::CodexCli {
            return Ok(quota(req));
        }
        respond(req, &Script::default())
    })
    .await?;
    let card = wait_env_card(&h, &run).await?;
    assert!(card.options.iter().any(|o| o == "Reassign & Re-run"));
    let id = card.reruns[0]
        .step
        .strip_prefix("turn-")
        .ok_or("turn")?
        .parse()?;
    let row = h.engine.get_turn_usage(&run, id).await?.ok_or("row")?;
    assert_eq!(row.outcome, TurnStatus::QuotaExhausted);
    assert!(!h.mock.requests().iter().any(|req| req.member == row.member));
    // The first approval permits one probe. Approving its spawn failure cannot
    // reuse the original quota approval, even though the action is identical.
    approve_card(&h.engine, &run, &card, Some("Approve & Re-run")).await?;
    let spawn = wait_env_card(&h, &run).await?;
    approve_card(&h.engine, &run, &spawn, Some("Approve & Re-run")).await?;
    let card = wait_env_card(&h, &run).await?;
    assert!(card.title.contains("quota"));
    assert_eq!(
        h.mock
            .requests()
            .iter()
            .filter(|r| r.member == row.member)
            .count(),
        1
    );
    h.engine
        .resolve_decision(
            &run,
            &card.id,
            swarm_engine::DecisionResolution {
                approved: true,
                choice: Some("reassign".into()),
                reassign: Some(swarm_core::controls::ModelReassignmentInput {
                    target: None,
                    driver: Some(DriverKind::CodexCli),
                    provider: "openai".into(),
                    model: "gpt-replacement".into(),
                    override_family_rule: false,
                    reason: None,
                }),
                ..swarm_engine::DecisionResolution::default()
            },
            Actor::Owner,
        )
        .await?;
    assert!(
        done(&h, &run)
            .await?
            .iter()
            .any(|r| r.member == row.member && r.model == "gpt-replacement")
    );
    Ok(())
}

mod resume;
