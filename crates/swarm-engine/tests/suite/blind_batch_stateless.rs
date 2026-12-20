//! End-to-end drill proving every multi-batch blind judge turn (and coverage follow-up) runs
//! statelessly with no leaked session handle, isolated diff content, fresh-context note, and
//! deduplicated finding/coverage accumulation across `JudgeFollowup` transitions.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use swarm_checks::ProjectCheckRegistry;
use swarm_core::controls::Actor;
use swarm_core::ids::MemberName;
use swarm_core::ports::{TurnOutcome, TurnRequest};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, VerifierLens};
use swarm_drivers::DriverError;
use swarm_store::RunStore;

use crate::common::{Harness, Res, Script, WAIT, respond, spec};
use crate::support::{batch_diff_files, clean_judge_reply, ok_json, plan_or_build_large_files};

fn assert_only_part(prompt: &str, expected: usize) {
    assert!(
        prompt.contains(&format!("// PART-{expected}")),
        "missing expected PART-{expected} marker"
    );
    for other in 1..=3 {
        if other != expected {
            assert!(
                !prompt.contains(&format!("// PART-{other}")),
                "batch {expected} leaked PART-{other} diff marker"
            );
        }
    }
}

fn assert_judge_request_stateless(req: &TurnRequest) {
    assert!(req.blinded, "blind judge request must stay blinded");
    assert_eq!(
        req.session_id, None,
        "blind judge request must never carry session_id"
    );
    assert_eq!(
        req.prior_session_cost_micros, None,
        "blind judge request must never carry prior_session_cost_micros"
    );
}

#[expect(
    clippy::too_many_lines,
    reason = "3-batch + coverage follow-up stateless judge drill"
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blind_judge_batches_and_followup_run_statelessly_with_accumulated_state() -> Res<()> {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen_reqs: Arc<Mutex<Vec<TurnRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let (calls_c, seen_c) = (Arc::clone(&calls), Arc::clone(&seen_reqs));
    let script = Script::default();

    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        if let Some(res) = plan_or_build_large_files(req, "stateless", 3) {
            return res;
        }
        if (req.role, req.lens) == (RoleId::Verifier, Some(VerifierLens::BlindJudge)) {
            assert_judge_request_stateless(req);
            seen_c
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(req.clone());
            if req.member.as_str() != "judge-1-1" {
                return Ok(clean_judge_reply(req));
            }
            let files = batch_diff_files(&req.prompt);
            let call = calls_c.fetch_add(1, Ordering::SeqCst);
            let body = match call {
                0 => {
                    assert_eq!(files, vec!["src/part1.rs"]);
                    assert_only_part(&req.prompt, 1);
                    assert!(req.prompt.contains("IMPORTANT (batch 1 of 3):"));
                    assert!(req.prompt.contains("NOTE (stateless batch 1 of 3):"));
                    (
                        "sess-j1-b1",
                        serde_json::json!({
                            "findings": [
                                {"severity": "P2", "file_path": "src/part1.rs", "summary": "shared-note"},
                                {"severity": "P2", "file_path": "src/part1.rs", "summary": "b1-only"}
                            ],
                            "reviewed_files": ["src/part1.rs"]
                        }),
                    )
                }
                1 => {
                    assert_eq!(files, vec!["src/part2.rs"]);
                    assert_only_part(&req.prompt, 2);
                    assert!(req.prompt.contains("IMPORTANT (batch 2 of 3):"));
                    assert!(req.prompt.contains("NOTE (stateless batch 2 of 3):"));
                    (
                        "sess-j1-b2",
                        serde_json::json!({
                            "findings": [
                                {"severity": "P2", "file_path": "src/part1.rs", "summary": "shared-note"},
                                {"severity": "P2", "file_path": "src/part2.rs", "summary": "b2-only"}
                            ],
                            "reviewed_files": ["src/part2.rs"]
                        }),
                    )
                }
                2 => {
                    assert_eq!(files, vec!["src/part3.rs"]);
                    assert_only_part(&req.prompt, 3);
                    assert!(req.prompt.contains("IMPORTANT (batch 3 of 3):"));
                    assert!(req.prompt.contains("NOTE (stateless batch 3 of 3):"));
                    (
                        "sess-j1-b3",
                        serde_json::json!({
                            "findings": [
                                {"severity": "P2", "file_path": "src/part3.rs", "summary": "b3-only"}
                            ],
                            "reviewed_files": []
                        }),
                    )
                }
                _ => {
                    assert_eq!(files, vec!["src/part3.rs"]);
                    assert_only_part(&req.prompt, 3);
                    (
                        "sess-j1-fu",
                        serde_json::json!({
                            "findings": [
                                {"severity": "P2", "file_path": "src/part3.rs", "summary": "fu-only"}
                            ],
                            "reviewed_files": ["src/part3.rs"]
                        }),
                    )
                }
            };
            return Ok(ok_json(body.0, &body.1));
        }
        respond(req, &script)
    };

    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "stateless-judge",
                "sb",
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
    assert_eq!(calls.load(Ordering::SeqCst), 4);

    {
        let recorded = seen_reqs.lock().unwrap_or_else(PoisonError::into_inner);
        let j1_reqs: Vec<_> = recorded
            .iter()
            .filter(|r| r.member.as_str() == "judge-1-1")
            .collect();
        assert_eq!(j1_reqs.len(), 4);
        for req in &*recorded {
            assert_judge_request_stateless(req);
        }
    }

    let store = RunStore::open(h.home.join("runs").join(run.as_str()).join("run.db")).await?;
    let j1_member = store
        .get_member(&MemberName::parse("judge-1-1")?)
        .await?
        .ok_or("missing judge-1-1 member row")?;
    assert_eq!(
        j1_member.record.session_id, None,
        "RunStore must never persist a session_id for blind judges"
    );

    let round = h
        .engine
        .list_council_rounds(&run)
        .await?
        .pop()
        .ok_or("missing council round")?;
    let summaries: Vec<&str> = round.findings.iter().map(|f| f.summary.as_str()).collect();
    assert_eq!(
        summaries.iter().filter(|&&s| s == "shared-note").count(),
        1,
        "duplicate finding across batches must deduplicate: {summaries:?}"
    );
    for expected in ["shared-note", "b1-only", "b2-only", "b3-only", "fu-only"] {
        assert!(
            summaries.contains(&expected),
            "missing accumulated finding {expected:?} in {summaries:?}"
        );
    }
    assert_eq!(round.findings.len(), 5, "{summaries:?}");

    let j1_cov = &round.judge_coverage[&MemberName::parse("judge-1-1")?];
    assert!(j1_cov.is_complete(), "coverage incomplete: {j1_cov:?}");
    assert_eq!(
        j1_cov.reviewed_files,
        vec!["src/part1.rs", "src/part2.rs", "src/part3.rs"]
    );

    let j1_steps: Vec<_> = h
        .engine
        .list_turn_usage(&run, false)
        .await?
        .into_iter()
        .filter(|s| s.member.as_str() == "judge-1-1")
        .collect();
    assert_eq!(j1_steps.len(), 4);
    let step_covs: Vec<Vec<String>> = j1_steps
        .iter()
        .map(|s| {
            s.review_coverage
                .as_ref()
                .map(|c| c.reviewed_files.clone())
                .unwrap_or_default()
        })
        .collect();
    assert_eq!(
        step_covs,
        vec![
            vec!["src/part1.rs".to_owned()],
            vec!["src/part2.rs".to_owned()],
            Vec::<String>::new(),
            vec!["src/part3.rs".to_owned()],
        ]
    );

    h.engine.shutdown().await;
    Ok(())
}
