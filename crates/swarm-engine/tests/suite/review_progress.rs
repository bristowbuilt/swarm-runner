//! Real-path drills for per-batch review progress durability across Hub restarts and
//! split-file (>160 KB) `ignored_unshown_claims` accounting.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use swarm_core::controls::Actor;

use swarm_checks::ProjectCheckRegistry;
use swarm_core::ids::MemberName;
use swarm_core::ports::{TurnOutcome, TurnRequest, TurnStatus};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics, VerifierLens};
use swarm_drivers::{DriverError, DriverExecutor, MockDriverExecutor};
use tokio::sync::{Notify, watch};

use crate::common::{
    Harness, Res, Script, WAIT, commit_all, engine_options, git, open_engine, respond, spec, write,
};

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

fn plan_or_build_three_files(
    req: &TurnRequest,
    ticket_id: &str,
) -> Option<Result<TurnOutcome, DriverError>> {
    let ws = Path::new(&req.workspace_path);
    match req.role {
        RoleId::Coordinator => Some(Ok(MockDriverExecutor::completed(
            "sess-coord",
            &serde_json::json!({
                "tickets": [{
                    "id": ticket_id,
                    "title": "Three large files",
                    "goal": "write three >100KB files",
                    "owned_paths": ["src/**"]
                }]
            })
            .to_string(),
            UsageMetrics::default(),
        ))),
        RoleId::Builder if !req.member.as_str().starts_with("fix-") => {
            for idx in 1..=3 {
                let body = format!(
                    "{}// PART-{idx}\n",
                    format!("// pad-{idx}-padding\n").repeat(6500)
                );
                if let Err(e) = write(ws, &format!("src/part{idx}.rs"), &body) {
                    return Some(Err(io_err(e)));
                }
            }
            Some(Ok(MockDriverExecutor::completed(
                "sess-build",
                r#"{"summary":"wrote three large files"}"#,
                UsageMetrics::default(),
            )))
        }
        _ => None,
    }
}

struct ParkingBatchDriver {
    inner: Arc<MockDriverExecutor>,
    park_lens: VerifierLens,
    park_on_call: usize,
    seen: AtomicUsize,
    parked: Arc<Notify>,
    was_parked: AtomicBool,
}

impl DriverExecutor for ParkingBatchDriver {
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

fn setup_fixture(base: &Path) -> Res<(std::path::PathBuf, std::path::PathBuf, std::path::PathBuf)> {
    let repo = base.join("repo");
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
    write(&repo, ".swarm/jigs/sh/check", "#!/bin/sh\nexit 0\n")?;
    write(&repo, "src/base.txt", "base\n")?;
    commit_all(&repo, "initial")?;
    let home = base.join("home");
    std::fs::create_dir_all(&home)?;
    let cfg = home.join("owner-config.toml");
    write(
        &home,
        "owner-config.toml",
        "[sandbox]\nmode = \"off\"\n\n\
         [models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\n\n\
         [models.roles.verifier]\ndriver = \"claude_cli\"\nprovider = \"antigravity\"\nmodel = \"gemini-pro\"\n",
    )?;
    Ok((repo, home, cfg))
}

fn three_batch_pre_handler(
    lens: VerifierLens,
) -> impl Fn(&TurnRequest) -> Result<TurnOutcome, DriverError> + Send + Sync {
    let pre_calls = Arc::new(AtomicUsize::new(0));
    let script = Script::default();
    move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        if let Some(res) = plan_or_build_three_files(req, "b3") {
            return res;
        }
        match (req.role, req.lens) {
            (RoleId::Verifier, Some(l))
                if l == lens
                    && (lens != VerifierLens::BlindJudge || req.member.as_str() == "judge-1-1") =>
            {
                let n = pre_calls.fetch_add(1, Ordering::SeqCst);
                let files = batch_diff_files(&req.prompt);
                let body = if lens == VerifierLens::DiffReview {
                    serde_json::json!({
                        "approved": true,
                        "summary": format!("batch {} ok", n + 1),
                        "reviewed_files": files,
                    })
                } else {
                    // Batch 2 (n == 1) records a P1 finding that must survive the Hub stop in batch 3.
                    let findings = if n == 1 {
                        serde_json::json!([{
                            "severity": "P1",
                            "file_path": "src/part2.rs",
                            "summary": "batch-2 P1 finding"
                        }])
                    } else {
                        serde_json::json!([])
                    };
                    serde_json::json!({
                        "findings": findings,
                        "reviewed_files": files,
                    })
                };
                Ok(MockDriverExecutor::completed(
                    "sess-pre",
                    &body.to_string(),
                    UsageMetrics::default(),
                ))
            }
            (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => Ok(clean_judge_reply(req)),
            _ => respond(req, &script),
        }
    }
}

async fn run_three_batch_restart(rigour: Rigour, lens: VerifierLens, label: &str) -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, home, cfg) = setup_fixture(tmp.path())?;
    let parked = Arc::new(Notify::new());
    // Park on call index 2 (batch 3, after batch 1 and batch 2 have both completed normally).
    let driver = Arc::new(ParkingBatchDriver {
        inner: Arc::new(MockDriverExecutor::with_handler(three_batch_pre_handler(
            lens,
        ))),
        park_lens: lens,
        park_on_call: 2,
        seen: AtomicUsize::new(0),
        parked: Arc::clone(&parked),
        was_parked: AtomicBool::new(false),
    });
    let engine = swarm_engine::EngineManager::open(
        engine_options(&home, &cfg),
        Arc::clone(&driver) as Arc<dyn DriverExecutor>,
        ProjectCheckRegistry::new(),
    )
    .await?;
    let repo_entry = engine.register_repo(&repo, None).await?;
    let run = engine
        .launch_run(
            spec(&repo_entry.id, label, "three", rigour, None),
            Actor::Owner,
        )
        .await?;
    if !driver.was_parked.load(Ordering::SeqCst) {
        tokio::time::timeout(WAIT, parked.notified()).await?;
    }
    engine.shutdown().await;

    // After restart, record every batch delivered to the resumed reviewer/judge (round 1).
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
                    serde_json::json!({ "approved": true, "summary": "part3 ok", "reviewed_files": files })
                } else {
                    serde_json::json!({ "findings": [], "reviewed_files": files })
                };
                return Ok(MockDriverExecutor::completed(
                    "sess-post",
                    &body.to_string(),
                    UsageMetrics::default(),
                ));
            }
            if req.lens == Some(VerifierLens::BlindJudge) {
                return Ok(clean_judge_reply(req));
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
    assert_eq!(
        seen,
        vec![vec!["src/part3.rs".to_owned()]],
        "only batch 3 should be delivered after restart during batch 3 (got {seen:?})"
    );
    if lens == VerifierLens::BlindJudge {
        let rounds = restarted.list_council_rounds(&run).await?;
        let first_round = rounds
            .iter()
            .find(|r| r.id == "council-1")
            .ok_or("missing council-1")?;
        assert!(
            first_round
                .findings
                .iter()
                .any(|f| f.summary == "batch-2 P1 finding" && f.file_path == "src/part2.rs"),
            "batch-2 P1 finding must survive Hub stop during batch 3: {:?}",
            first_round.findings
        );
    }
    restarted.shutdown().await;
    Ok(())
}

/// Three batches, a P1 finding in batch 2, Hub stops during batch 3 (with no fault card):
/// after restart, batch 3 alone is delivered and batch 2's finding is in the council verdict.
/// Same for a 3-batch `DiffReview`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_batch_review_restart_during_batch_three_preserves_batch_two_progress() -> Res<()> {
    run_three_batch_restart(Rigour::Standard, VerifierLens::BlindJudge, "judge-b3").await?;
    run_three_batch_restart(Rigour::Fast, VerifierLens::DiffReview, "diff-b3").await?;
    Ok(())
}

/// A single hand-written file over 160 KB is split across two batches (part 1 of 2, part 2 of 2).
/// Listing the file in `reviewed_files` on part 1 does not credit it early (part 2 is still
/// delivered), and once part 2 is delivered and covered, `ignored_unshown_claims` must be empty
/// on both the step records and the council round coverage.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn split_large_file_listed_before_final_part_not_flagged_in_ignored_unshown_claims() -> Res<()>
{
    let diff_batches = Arc::new(AtomicUsize::new(0));
    let judge_batches = Arc::new(AtomicUsize::new(0));
    let db = Arc::clone(&diff_batches);
    let jb = Arc::clone(&judge_batches);
    let script = Script::default();
    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        let ws = Path::new(&req.workspace_path);
        match (req.role, req.lens) {
            (RoleId::Coordinator, _) => Ok(MockDriverExecutor::completed(
                "sess-coord",
                r#"{"tickets":[{"id":"big","title":"Single >160KB file","goal":"write huge file","owned_paths":["src/**"]}]}"#,
                UsageMetrics::default(),
            )),
            (RoleId::Builder, _) => {
                // ~220 KB single file -> split into 2 batches (> 160 KB MAX_REVIEW_BATCH_BYTES).
                let body = "// huge-file-line-padding\n".repeat(9000);
                write(ws, "src/huge.rs", &body).map_err(io_err)?;
                Ok(MockDriverExecutor::completed(
                    "sess-build",
                    r#"{"summary":"wrote huge file"}"#,
                    UsageMetrics::default(),
                ))
            }
            (RoleId::Verifier, Some(VerifierLens::DiffReview)) => {
                db.fetch_add(1, Ordering::SeqCst);
                Ok(MockDriverExecutor::completed(
                    "sess-diff",
                    r#"{"approved":true,"summary":"reviewed","reviewed_files":["src/huge.rs"]}"#,
                    UsageMetrics::default(),
                ))
            }
            (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => {
                if req.member.as_str() == "judge-1-1" {
                    jb.fetch_add(1, Ordering::SeqCst);
                }
                Ok(MockDriverExecutor::completed(
                    "sess-judge",
                    r#"{"findings":[],"reviewed_files":["src/huge.rs"]}"#,
                    UsageMetrics::default(),
                ))
            }
            _ => respond(req, &script),
        }
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;

    // Fast rigour: DiffReview over split single file.
    let run_fast = h
        .engine
        .launch_run(
            spec(&h.repo_entry.id, "split-diff", "big", Rigour::Fast, None),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run_fast, WAIT).await?,
        RunState::Completed
    );
    assert_eq!(
        diff_batches.load(Ordering::SeqCst),
        2,
        "both parts of split file must be delivered to DiffReview"
    );
    for step in h
        .engine
        .list_turn_usage(&run_fast, false)
        .await?
        .into_iter()
        .filter(|s| s.member.as_str().starts_with("review-"))
    {
        let cov = step.review_coverage.as_ref().ok_or("missing coverage")?;
        assert!(
            cov.ignored_unshown_claims.is_empty(),
            "partially-shown split file must not appear in ignored_unshown_claims: {cov:?}"
        );
    }

    // Standard rigour: BlindJudge over split single file.
    let run_std = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "split-judge",
                "big",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run_std, WAIT).await?,
        RunState::Completed
    );
    assert_eq!(
        judge_batches.load(Ordering::SeqCst),
        2,
        "both parts of split file must be delivered to BlindJudge"
    );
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
    assert_eq!(j1_cov.reviewed_files, vec!["src/huge.rs"]);
    assert!(
        j1_cov.ignored_unshown_claims.is_empty(),
        "covered split file must not remain in ignored_unshown_claims: {j1_cov:?}"
    );
    assert!(
        !round.coverage_summary().contains("ignored unshown"),
        "coverage summary must not report ignored unshown claims: {}",
        round.coverage_summary()
    );
    h.engine.shutdown().await;
    Ok(())
}
