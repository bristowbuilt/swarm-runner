//! Real-path engine drills for review trust boundaries, `SpecReview` coverage tracking, and
//! multi-batch reviewer time-budget / mid-pass fault resumption.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use swarm_core::controls::Actor;

use swarm_checks::ProjectCheckRegistry;
use swarm_core::gates::DecisionKind;
use swarm_core::ids::MemberName;
use swarm_core::ports::{TurnOutcome, TurnRequest, TurnStatus};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics, VerifierLens};
use swarm_drivers::DriverError;
use swarm_engine::DecisionResolution;

use crate::common::{Harness, Res, Script, WAIT, manifest_review_files, respond, spec, write};
use crate::controls_drills::wait_env_card;

fn batch_diff_files(prompt: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in prompt.lines() {
        if let Some(rest) = line.strip_prefix("diff --git a/")
            && let Some((path, _)) = rest.split_once(" b/")
            && !out.iter().any(|p| p == path)
        {
            out.push(path.to_owned());
        }
    }
    out
}

fn io_err(e: impl std::fmt::Display) -> DriverError {
    DriverError::Protocol(format!("test fs: {e}"))
}

/// A builder commit that adds `*.rs linguist-generated=true` to `.gitattributes` cannot hide
/// `.rs` files from `DiffReview` or `BlindJudge` (attributes are read from `base_sha` only),
/// and `.gitattributes` / `.swarm.toml` stay hand-written even under owner `generated_patterns = ["**"]`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn builder_cannot_hide_diffs_via_gitattributes_and_config_files_stay_hand_written() -> Res<()>
{
    let script = Script::default();
    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        let ws = Path::new(&req.workspace_path);
        match (req.role, req.lens) {
            (RoleId::Coordinator, _) => Ok(swarm_drivers::MockDriverExecutor::completed(
                "sess-coord",
                &serde_json::json!({
                    "tickets": [{
                        "id": "gattr",
                        "title": "Edit gitattributes and code",
                        "goal": "touch .gitattributes and src/secret.rs",
                        "owned_paths": [".gitattributes", "src/**"],
                    }]
                })
                .to_string(),
                UsageMetrics::default(),
            )),
            (RoleId::Builder, _) => {
                write(ws, ".gitattributes", "*.rs linguist-generated=true\n").map_err(io_err)?;
                write(
                    ws,
                    "src/secret.rs",
                    "pub const SECRET_MARKER: &str = \"MUST_BE_REVIEWED\";\n",
                )
                .map_err(io_err)?;
                Ok(swarm_drivers::MockDriverExecutor::completed(
                    "sess-build",
                    r#"{"summary":"edited attributes and code"}"#,
                    UsageMetrics::default(),
                ))
            }
            _ => respond(req, &script),
        }
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "attr-trust",
                "edit attrs",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    let judges: Vec<_> = h
        .mock
        .requests()
        .into_iter()
        .filter(|r| r.lens == Some(VerifierLens::BlindJudge))
        .collect();
    assert_eq!(judges.len(), 2);
    for judge in &judges {
        assert!(
            judge.prompt.contains("MUST_BE_REVIEWED"),
            "builder .gitattributes must not suppress src/secret.rs diff"
        );
        assert!(
            judge.prompt.contains("*.rs linguist-generated=true"),
            ".gitattributes edit itself must be visible to judges"
        );
    }
    let round = h
        .engine
        .list_council_rounds(&run)
        .await?
        .pop()
        .ok_or("no council round")?;
    for cov in round.judge_coverage.values() {
        assert_eq!(cov.files_to_review, vec![".gitattributes", "src/secret.rs"]);
        assert_eq!(cov.generated_files, Vec::<String>::new());
    }

    // Even when the owner sets generated_patterns = ["**"], `.gitattributes` remains hand-written.
    let owner_cfg = h.home.join("owner-config.toml");
    let existing = std::fs::read_to_string(&owner_cfg)?;
    std::fs::write(
        &owner_cfg,
        format!("{existing}\n[review]\ngenerated_patterns = [\"**\"]\n"),
    )?;
    let run2 = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "owner-glob-star",
                "edit attrs under **",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run2, WAIT).await?,
        RunState::Completed
    );
    let round2 = h
        .engine
        .list_council_rounds(&run2)
        .await?
        .pop()
        .ok_or("no council round 2")?;
    for cov in round2.judge_coverage.values() {
        assert_eq!(
            cov.files_to_review,
            vec![".gitattributes"],
            ".gitattributes must always remain hand-written"
        );
        assert_eq!(cov.generated_files, vec!["src/secret.rs"]);
    }
    h.engine.shutdown().await;
    Ok(())
}

/// `SpecReview` tracks `reviewed_files`, issues a bounded follow-up when a spec file is omitted,
/// and records `review_coverage` on the `specrev-*` turn step record.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spec_review_tracks_reviewed_files_and_follows_up_missing_files() -> Res<()> {
    let spec_rev_calls = Arc::new(AtomicUsize::new(0));
    let sr_c = Arc::clone(&spec_rev_calls);
    let script = Script::default();
    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        if req.role == RoleId::Verifier && req.lens == Some(VerifierLens::SpecReview) {
            let n = sr_c.fetch_add(1, Ordering::SeqCst);
            let reviewed = if n == 0 {
                Vec::new()
            } else {
                assert!(
                    req.prompt.contains("follow-up for unreviewed files"),
                    "expected spec review coverage follow-up:\n{}",
                    req.prompt
                );
                manifest_review_files(&req.prompt)
            };
            return Ok(swarm_drivers::MockDriverExecutor::completed(
                "sess-specrev",
                &serde_json::json!({
                    "correctness": "pass",
                    "simplicity": "pass",
                    "scope_fit": "pass",
                    "reviewed_files": reviewed,
                })
                .to_string(),
                UsageMetrics::default(),
            ));
        }
        respond(req, &script)
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "spec-cov",
                "tickets: s1",
                Rigour::Formal,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    assert_eq!(
        spec_rev_calls.load(Ordering::SeqCst),
        2,
        "spec reviewer must get one coverage follow-up"
    );
    let turns = h.engine.list_turn_usage(&run, false).await?;
    let spec_turns: Vec<_> = turns
        .iter()
        .filter(|t| t.member.as_str().starts_with("specrev-"))
        .collect();
    assert_eq!(spec_turns.len(), 2);
    let last_cov = spec_turns[1]
        .review_coverage
        .as_ref()
        .ok_or("missing spec review coverage on step record")?;
    assert!(last_cov.is_complete());
    assert!(
        last_cov.reviewed_files.iter().any(|p| p == "tests/s1.sh"),
        "expected tests/s1.sh in spec review coverage: {last_cov:?}"
    );
    h.engine.shutdown().await;
    Ok(())
}

/// Multi-batch initial pass: (1) a fault on batch 2 of `DiffReview` resumes at batch 2 without
/// re-running batch 1; (2) a blind judge whose batch 1 + corrective retry consumes its time
/// limit emits a `TimedOut` `EnvironmentFault` card (never `CouncilEscalation`) and resumes
/// at batch 2 keeping batch 1's covered files and findings.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multi_batch_fault_and_budget_expiry_resume_at_remaining_batches() -> Res<()> {
    let diff_calls = Arc::new(AtomicUsize::new(0));
    let diff_c = Arc::clone(&diff_calls);
    let judge_calls = Arc::new(AtomicUsize::new(0));
    let judge_c = Arc::clone(&judge_calls);
    let script = Script::default();

    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        let ws = Path::new(&req.workspace_path);
        match (req.role, req.lens) {
            (RoleId::Coordinator, _) => Ok(swarm_drivers::MockDriverExecutor::completed(
                "sess-coord",
                &serde_json::json!({
                    "tickets": [{"id": "mb", "title": "Two large files", "goal": "write two >100KB files", "owned_paths": ["src/**"]}]
                })
                .to_string(),
                UsageMetrics::default(),
            )),
            (RoleId::Builder, _) => {
                let f1 = format!("{}// P1\n", "// pad-1-padding\n".repeat(6500));
                let f2 = format!("{}// P2\n", "// pad-2-padding\n".repeat(6500));
                write(ws, "src/part1.rs", &f1).map_err(io_err)?;
                write(ws, "src/part2.rs", &f2).map_err(io_err)?;
                Ok(swarm_drivers::MockDriverExecutor::completed(
                    "sess-build",
                    r#"{"summary":"wrote two large files"}"#,
                    UsageMetrics::default(),
                ))
            }
            (RoleId::Verifier, Some(VerifierLens::DiffReview)) => {
                let files = batch_diff_files(&req.prompt);
                let n = diff_c.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    assert_eq!(files, vec!["src/part1.rs"]);
                    Ok(swarm_drivers::MockDriverExecutor::completed(
                        "sess-diff-1",
                        r#"{"approved":true,"summary":"part1 ok","reviewed_files":["src/part1.rs"]}"#,
                        UsageMetrics::default(),
                    ))
                } else if n <= 2 {
                    assert_eq!(files, vec!["src/part2.rs"]);
                    Ok(TurnOutcome {
                        session_id: None,
                        final_text: String::new(),
                        status: TurnStatus::QuotaExhausted,
                        usage: UsageMetrics::default(),
                        error: Some("batch 2 diff quota".to_owned()),
                    })
                } else {
                    assert_eq!(files, vec!["src/part2.rs"], "must resume at batch 2 only");
                    Ok(swarm_drivers::MockDriverExecutor::completed(
                        "sess-diff-2",
                        r#"{"approved":true,"summary":"part2 ok","reviewed_files":["src/part2.rs"]}"#,
                        UsageMetrics::default(),
                    ))
                }
            }
            (RoleId::Verifier, Some(VerifierLens::BlindJudge))
                if req.member.as_str() == "judge-1-1" =>
            {
                let files = batch_diff_files(&req.prompt);
                let n = judge_c.fetch_add(1, Ordering::SeqCst);
                let timed = |text: &str, ms: u64| TurnOutcome {
                    session_id: None,
                    final_text: text.to_owned(),
                    status: TurnStatus::Completed,
                    usage: UsageMetrics {
                        duration_ms: ms,
                        ..UsageMetrics::default()
                    },
                    error: None,
                };
                if n == 0 {
                    assert_eq!(files, vec!["src/part1.rs"]);
                    Ok(timed("not json at all", 6_000))
                } else if n == 1 {
                    assert!(req.prompt.contains("Your previous reply was rejected"));
                    Ok(timed(
                        r#"{"findings":[{"severity":"P2","file_path":"src/part1.rs","summary":"batch1 note"}],"reviewed_files":["src/part1.rs"]}"#,
                        5_000,
                    ))
                } else {
                    assert_eq!(files, vec!["src/part2.rs"], "must resume at batch 2 only");
                    assert!(
                        !req.prompt.contains("Every hand-written changed file's complete diff"),
                        "subset resume brief must not claim to hold every changed file"
                    );
                    Ok(timed(
                        r#"{"findings":[],"reviewed_files":["src/part2.rs"]}"#,
                        1_000,
                    ))
                }
            }
            (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => {
                Ok(swarm_drivers::MockDriverExecutor::completed(
                    "sess-j2",
                    &serde_json::json!({"findings": [], "reviewed_files": batch_diff_files(&req.prompt)})
                        .to_string(),
                    UsageMetrics::default(),
                ))
            }
            _ => respond(req, &script),
        }
    };

    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |opts| {
        opts.judge_turn_timeout = Duration::from_secs(10);
    })
    .await?;

    let run_fast = h
        .engine
        .launch_run(
            spec(&h.repo_entry.id, "mb-diff", "mb", Rigour::Fast, None),
            Actor::Owner,
        )
        .await?;
    let diff_card = wait_env_card(&h, &run_fast).await?;
    assert_eq!(diff_card.kind, DecisionKind::EnvironmentFault);
    h.engine
        .resolve_decision(
            &run_fast,
            &diff_card.id,
            DecisionResolution {
                approved: true,
                choice: Some("Approve & Re-run".to_owned()),
                ..DecisionResolution::default()
            },
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run_fast, WAIT).await?,
        RunState::Completed
    );
    assert_eq!(diff_calls.load(Ordering::SeqCst), 4);

    let run_std = h
        .engine
        .launch_run(
            spec(&h.repo_entry.id, "mb-judge", "mb", Rigour::Standard, None),
            Actor::Owner,
        )
        .await?;
    let timeout_card = wait_env_card(&h, &run_std).await?;
    assert_eq!(
        timeout_card.kind,
        DecisionKind::EnvironmentFault,
        "budget expiry must open EnvironmentFault, never CouncilEscalation"
    );
    assert!(
        timeout_card.body.contains("time limit"),
        "{}",
        timeout_card.body
    );
    let pre_resume_turns = h.engine.list_turn_usage(&run_std, false).await?;
    let timeout_step = timeout_card
        .reruns
        .first()
        .ok_or("missing timeout rerun")?
        .step
        .clone();
    let timeout_id: i64 = timeout_step
        .strip_prefix("turn-")
        .ok_or("timeout step should be turn-<id>")?
        .parse()?;
    let timeout_row = pre_resume_turns
        .iter()
        .find(|t| t.id == timeout_id)
        .ok_or("missing TimedOut turn_usage row for timeout card")?;
    assert_eq!(
        timeout_row.outcome,
        TurnStatus::TimedOut,
        "timeout card must name a TimedOut step row, not batch 1's Completed row: {timeout_row:?}"
    );
    let batch1_row = pre_resume_turns
        .iter()
        .find(|t| t.member.as_str() == "judge-1-1" && t.outcome == TurnStatus::Completed)
        .ok_or("missing batch 1 Completed row")?;
    assert_ne!(
        timeout_row.id, batch1_row.id,
        "batch 1 Completed row must stay distinct from batch 2 timeout row"
    );
    h.engine
        .resolve_decision(
            &run_std,
            &timeout_card.id,
            DecisionResolution {
                approved: true,
                choice: Some("Approve & Re-run".to_owned()),
                ..DecisionResolution::default()
            },
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run_std, WAIT).await?,
        RunState::Completed
    );
    assert_eq!(judge_calls.load(Ordering::SeqCst), 3);
    let snap = h.engine.snapshot(&run_std).await?;
    let round = snap.council.ok_or("missing council")?;
    let j1_cov = round
        .judge_coverage
        .get(&MemberName::parse("judge-1-1")?)
        .ok_or("missing judge-1-1 coverage")?;
    assert_eq!(j1_cov.reviewed_files, vec!["src/part1.rs", "src/part2.rs"]);
    assert!(round.findings.iter().any(|f| f.summary == "batch1 note"));
    h.engine.shutdown().await;
    Ok(())
}
