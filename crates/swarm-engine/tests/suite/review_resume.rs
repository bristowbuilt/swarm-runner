//! Real-path drills for review delivery trust, ignored unshown claims, and Hub-restart
//! preservation of multi-batch review followups.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use swarm_core::controls::Actor;

use swarm_checks::ProjectCheckRegistry;
use swarm_core::gates::DecisionKind;
use swarm_core::ids::MemberName;
use swarm_core::ports::{TurnOutcome, TurnRequest, TurnStatus};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics, VerifierLens};
use swarm_drivers::{DriverError, DriverExecutor, MockDriverExecutor};
use swarm_engine::DecisionResolution;
use tokio::sync::{Notify, watch};

use crate::common::{Harness, Res, Script, WAIT, open_engine, respond, spec, write};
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

fn clean_judge_reply(req: &TurnRequest) -> TurnOutcome {
    MockDriverExecutor::completed(
        "sess-j2",
        &serde_json::json!({
            "findings": [],
            "reviewed_files": batch_diff_files(&req.prompt)
        })
        .to_string(),
        UsageMetrics::default(),
    )
}

fn approve_retry() -> DecisionResolution {
    DecisionResolution {
        approved: true,
        choice: Some("Approve & Re-run".to_owned()),
        ..DecisionResolution::default()
    }
}

fn quota_fault(msg: &str) -> TurnOutcome {
    TurnOutcome {
        session_id: None,
        final_text: String::new(),
        status: TurnStatus::QuotaExhausted,
        usage: UsageMetrics::default(),
        error: Some(msg.to_owned()),
    }
}

fn plan_or_build(req: &TurnRequest, ticket_id: &str) -> Option<Result<TurnOutcome, DriverError>> {
    let ws = Path::new(&req.workspace_path);
    match req.role {
        RoleId::Coordinator => Some(Ok(MockDriverExecutor::completed(
            "sess-coord",
            &serde_json::json!({
                "tickets": [{
                    "id": ticket_id,
                    "title": "Two large files",
                    "goal": "write two >100KB files",
                    "owned_paths": ["src/**"]
                }]
            })
            .to_string(),
            UsageMetrics::default(),
        ))),
        RoleId::Builder => {
            let f1 = format!("{}// P1\n", "// pad-1-padding\n".repeat(6500));
            let f2 = format!("{}// P2\n", "// pad-2-padding\n".repeat(6500));
            if let Err(e) = write(ws, "src/part1.rs", &f1) {
                return Some(Err(io_err(e)));
            }
            if let Err(e) = write(ws, "src/part2.rs", &f2) {
                return Some(Err(io_err(e)));
            }
            Some(Ok(MockDriverExecutor::completed(
                "sess-build",
                r#"{"summary":"wrote two large files"}"#,
                UsageMetrics::default(),
            )))
        }
        _ => None,
    }
}

/// A reviewer claiming files from a later batch that were never shown in batch 1 does NOT get
/// credit for those files: the unshown claims are ignored and noted in `ReviewCoverage` and the
/// council coverage summary, and batch 2 is still delivered (and resumed after a fault).
fn unshown_claim_handler(
    diff_calls: Arc<AtomicUsize>,
    judge_calls: Arc<AtomicUsize>,
) -> impl Fn(&TurnRequest) -> Result<TurnOutcome, DriverError> + Send + Sync {
    let script = Script::default();
    move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        if let Some(res) = plan_or_build(req, "unshown") {
            return res;
        }
        match (req.role, req.lens) {
            (RoleId::Verifier, Some(VerifierLens::DiffReview)) => {
                let files = batch_diff_files(&req.prompt);
                let n = diff_calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    assert_eq!(files, vec!["src/part1.rs"]);
                    Ok(MockDriverExecutor::completed(
                        "sess-diff-1",
                        r#"{"approved":true,"summary":"claimed both","reviewed_files":["src/part1.rs","src/part2.rs"]}"#,
                        UsageMetrics::default(),
                    ))
                } else if n <= 2 {
                    assert_eq!(files, vec!["src/part2.rs"], "part2 must still be delivered");
                    Ok(quota_fault("diff batch 2 quota"))
                } else {
                    assert_eq!(files, vec!["src/part2.rs"], "resumed batch 2 only");
                    Ok(MockDriverExecutor::completed(
                        "sess-diff-2",
                        r#"{"approved":true,"summary":"part2 reviewed","reviewed_files":["src/part2.rs"]}"#,
                        UsageMetrics::default(),
                    ))
                }
            }
            (RoleId::Verifier, Some(VerifierLens::BlindJudge))
                if req.member.as_str() == "judge-1-1" =>
            {
                let files = batch_diff_files(&req.prompt);
                let n = judge_calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    assert_eq!(files, vec!["src/part1.rs"]);
                    Ok(MockDriverExecutor::completed(
                        "sess-j1-1",
                        r#"{"findings":[],"reviewed_files":["src/part1.rs","src/part2.rs"]}"#,
                        UsageMetrics::default(),
                    ))
                } else if n <= 2 {
                    assert_eq!(files, vec!["src/part2.rs"], "judge batch 2 must run");
                    Ok(quota_fault("judge batch 2 quota"))
                } else {
                    assert_eq!(files, vec!["src/part2.rs"], "judge resumes batch 2 only");
                    Ok(MockDriverExecutor::completed(
                        "sess-j1-2",
                        r#"{"findings":[],"reviewed_files":["src/part2.rs"]}"#,
                        UsageMetrics::default(),
                    ))
                }
            }
            (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => Ok(clean_judge_reply(req)),
            _ => respond(req, &script),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unshown_file_claims_are_ignored_noted_and_remaining_batches_still_run() -> Res<()> {
    let diff_calls = Arc::new(AtomicUsize::new(0));
    let judge_calls = Arc::new(AtomicUsize::new(0));
    let handler = unshown_claim_handler(Arc::clone(&diff_calls), Arc::clone(&judge_calls));
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;

    // 1) Fast run exercises DiffReview with unshown claim + fault + resume.
    let run_fast = h
        .engine
        .launch_run(
            spec(&h.repo_entry.id, "un-diff", "mb", Rigour::Fast, None),
            Actor::Owner,
        )
        .await?;
    let diff_card = wait_env_card(&h, &run_fast).await?;
    assert_eq!(diff_card.kind, DecisionKind::EnvironmentFault);
    h.engine
        .resolve_decision(&run_fast, &diff_card.id, approve_retry(), Actor::Owner)
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run_fast, WAIT).await?,
        RunState::Completed
    );
    assert_eq!(diff_calls.load(Ordering::SeqCst), 4);
    let diff_steps: Vec<_> = h
        .engine
        .list_turn_usage(&run_fast, false)
        .await?
        .into_iter()
        .filter(|s| s.member.as_str().starts_with("review-") && s.review_coverage.is_some())
        .collect();
    assert_eq!(
        diff_steps.len(),
        2,
        "batch 1 and resumed batch 2 both recorded"
    );
    let b1_cov = diff_steps[0]
        .review_coverage
        .as_ref()
        .ok_or("missing batch 1 coverage")?;
    assert_eq!(b1_cov.reviewed_files, vec!["src/part1.rs"]);
    assert_eq!(
        b1_cov.ignored_unshown_claims,
        vec!["src/part2.rs"],
        "unshown claim must be noted in batch 1 step record coverage"
    );
    let b2_cov = diff_steps[1]
        .review_coverage
        .as_ref()
        .ok_or("missing batch 2 coverage")?;
    assert_eq!(b2_cov.reviewed_files, vec!["src/part2.rs"]);
    assert_eq!(b2_cov.ignored_unshown_claims, Vec::<String>::new());

    // 2) Standard run exercises BlindJudge with unshown claim + fault + resume.
    let run_std = h
        .engine
        .launch_run(
            spec(&h.repo_entry.id, "un-judge", "mb", Rigour::Standard, None),
            Actor::Owner,
        )
        .await?;
    let judge_card = wait_env_card(&h, &run_std).await?;
    assert_eq!(judge_card.kind, DecisionKind::EnvironmentFault);
    h.engine
        .resolve_decision(&run_std, &judge_card.id, approve_retry(), Actor::Owner)
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run_std, WAIT).await?,
        RunState::Completed
    );
    assert_eq!(judge_calls.load(Ordering::SeqCst), 4);
    let round = h
        .engine
        .list_council_rounds(&run_std)
        .await?
        .pop()
        .ok_or("missing council round")?;
    let j1_cov = round
        .judge_coverage
        .get(&MemberName::parse("judge-1-1")?)
        .ok_or("missing judge-1-1 coverage")?;
    assert_eq!(j1_cov.reviewed_files, vec!["src/part1.rs", "src/part2.rs"]);
    assert_eq!(j1_cov.ignored_unshown_claims, vec!["src/part2.rs"]);
    assert!(
        round
            .coverage_summary()
            .contains("ignored unshown claim(s): src/part2.rs"),
        "coverage summary must note ignored unshown claims: {}",
        round.coverage_summary()
    );
    h.engine.shutdown().await;
    Ok(())
}

/// Custom driver that parks an in-flight batch-2 re-run until Hub shutdown so we can verify
/// that `recover::pending_actions` preserves the `followup` across a real Hub restart.
struct ParkingDriver {
    inner: Arc<MockDriverExecutor>,
    park_lens: VerifierLens,
    park_on_call: usize,
    seen: AtomicUsize,
    parked: Arc<Notify>,
    was_parked: AtomicBool,
}

impl DriverExecutor for ParkingDriver {
    fn execute_turn<'a>(
        &'a self,
        request: &'a TurnRequest,
        timeout: Duration,
        mut cancel: watch::Receiver<bool>,
    ) -> swarm_drivers::BoxFuture<'a, Result<TurnOutcome, DriverError>> {
        Box::pin(async move {
            if request.lens == Some(self.park_lens)
                && (self.park_lens != VerifierLens::BlindJudge
                    || request.member.as_str() == "judge-1-1")
            {
                let n = self.seen.fetch_add(1, Ordering::SeqCst);
                if n == self.park_on_call {
                    self.was_parked.store(true, Ordering::SeqCst);
                    self.parked.notify_waiters();
                    let _ = cancel.wait_for(|c| *c).await;
                    return Ok(TurnOutcome {
                        session_id: None,
                        final_text: String::new(),
                        status: TurnStatus::Cancelled,
                        usage: UsageMetrics::default(),
                        error: Some("cancelled on shutdown".to_owned()),
                    });
                }
            }
            self.inner.execute_turn(request, timeout, cancel).await
        })
    }
}

fn pre_restart_handler(
    lens: VerifierLens,
) -> impl Fn(&TurnRequest) -> Result<TurnOutcome, DriverError> + Send + Sync {
    let pre_calls = Arc::new(AtomicUsize::new(0));
    let script = Script::default();
    move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        if let Some(res) = plan_or_build(req, "rst") {
            return res;
        }
        match (req.role, req.lens) {
            (RoleId::Verifier, Some(l))
                if l == lens
                    && (lens != VerifierLens::BlindJudge || req.member.as_str() == "judge-1-1") =>
            {
                if pre_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    let body = if lens == VerifierLens::DiffReview {
                        r#"{"approved":true,"summary":"part1 ok","reviewed_files":["src/part1.rs"]}"#
                    } else {
                        r#"{"findings":[{"severity":"P2","file_path":"src/part1.rs","summary":"kept across restart"}],"reviewed_files":["src/part1.rs"]}"#
                    };
                    Ok(MockDriverExecutor::completed(
                        "sess-b1",
                        body,
                        UsageMetrics::default(),
                    ))
                } else {
                    Ok(quota_fault("batch 2 quota"))
                }
            }
            (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => Ok(clean_judge_reply(req)),
            _ => respond(req, &script),
        }
    }
}

fn setup_restart_fixture(
    base: &Path,
) -> Res<(std::path::PathBuf, std::path::PathBuf, std::path::PathBuf)> {
    let repo = base.join("repo");
    std::fs::create_dir_all(&repo)?;
    crate::common::git(&repo, &["init", "-q", "-b", "main"])?;
    for (k, v) in [
        ("user.name", "Owner"),
        ("user.email", "owner@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        crate::common::git(&repo, &["config", k, v])?;
    }
    write(&repo, ".swarm.toml", "[project]\njigs = [\"sh\"]\n")?;
    write(&repo, ".swarm/jigs/sh/check", "#!/bin/sh\nexit 0\n")?;
    write(&repo, "src/base.txt", "base\n")?;
    crate::common::commit_all(&repo, "initial")?;
    let home = base.join("home");
    std::fs::create_dir_all(&home)?;
    let cfg = home.join("owner-config.toml");
    write(
        &home,
        "owner-config.toml",
        "[models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\n\n\
         [models.roles.verifier]\ndriver = \"claude_cli\"\nprovider = \"antigravity\"\nmodel = \"gemini-pro\"\n",
    )?;
    Ok((repo, home, cfg))
}

async fn run_restart_scenario(rigour: Rigour, lens: VerifierLens, label: &str) -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, home, cfg) = setup_restart_fixture(tmp.path())?;
    let parked = Arc::new(Notify::new());
    let driver = Arc::new(ParkingDriver {
        inner: Arc::new(MockDriverExecutor::with_handler(pre_restart_handler(lens))),
        park_lens: lens,
        park_on_call: 3,
        seen: AtomicUsize::new(0),
        parked: Arc::clone(&parked),
        was_parked: AtomicBool::new(false),
    });
    let engine = swarm_engine::EngineManager::open(
        crate::common::engine_options(&home, &cfg),
        Arc::clone(&driver) as Arc<dyn DriverExecutor>,
        ProjectCheckRegistry::new(),
    )
    .await?;
    let repo_entry = engine.register_repo(&repo, None).await?;
    let run = engine
        .launch_run(
            spec(&repo_entry.id, label, "mb", rigour, None),
            Actor::Owner,
        )
        .await?;
    let card = loop {
        if let Some(c) = engine
            .list_decisions(Some(&run))
            .await?
            .into_iter()
            .map(|v| v.card)
            .find(|c| {
                c.kind == DecisionKind::EnvironmentFault
                    && c.status == swarm_core::gates::DecisionStatus::Pending
            })
        {
            break c;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    engine
        .resolve_decision(&run, &card.id, approve_retry(), Actor::Owner)
        .await?;
    if !driver.was_parked.load(Ordering::SeqCst) {
        tokio::time::timeout(WAIT, parked.notified()).await?;
    }
    engine.shutdown().await;

    let post_files: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let post_files_c = Arc::clone(&post_files);
    let post_script = Script::default();
    let post_mock = Arc::new(MockDriverExecutor::with_handler(
        move |req: &TurnRequest| {
            if req.lens == Some(lens)
                && (lens != VerifierLens::BlindJudge || req.member.as_str() == "judge-1-1")
            {
                let files = batch_diff_files(&req.prompt);
                post_files_c
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(files.clone());
                let body = if lens == VerifierLens::DiffReview {
                    serde_json::json!({ "approved": true, "summary": "part2 ok", "reviewed_files": files })
                } else {
                    serde_json::json!({ "findings": [], "reviewed_files": files })
                };
                return Ok(MockDriverExecutor::completed(
                    "sess-post",
                    &body.to_string(),
                    UsageMetrics::default(),
                ));
            }
            respond(req, &post_script)
        },
    ));
    let restarted = open_engine(&home, &cfg, Arc::clone(&post_mock)).await?;
    assert_eq!(
        restarted.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    let seen = post_files
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(seen, vec![vec!["src/part2.rs".to_owned()]]);
    if lens == VerifierLens::BlindJudge {
        let round = restarted
            .list_council_rounds(&run)
            .await?
            .pop()
            .ok_or("missing council round")?;
        assert!(
            round
                .findings
                .iter()
                .any(|f| f.summary == "kept across restart")
        );
    }
    restarted.shutdown().await;
    Ok(())
}

/// Hub restart while a multi-batch `DiffReview` or `BlindJudge` re-run is in flight recovers
/// the `followup` from `run.db` so batch 1 is NOT re-sent after restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hub_restart_during_inflight_review_rerun_preserves_followup() -> Res<()> {
    run_restart_scenario(Rigour::Fast, VerifierLens::DiffReview, "diff-restart").await?;
    run_restart_scenario(Rigour::Standard, VerifierLens::BlindJudge, "judge-restart").await?;
    Ok(())
}
