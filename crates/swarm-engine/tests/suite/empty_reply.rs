//! Empty and malformed deliveries share a single corrective retry.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use swarm_checks::ProjectCheckRegistry;
use swarm_core::controls::Actor;
use swarm_core::ports::TurnStatus;
use swarm_core::types::{Rigour, VerifierLens};

use crate::common::{Harness, Res, Script, respond, spec};
use crate::support::{clean_judge_reply, wait_env_card};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn empty_and_malformed_judge_replies_share_one_correction() -> Res<()> {
    for (first, second) in [("  ", ""), ("invalid", ""), ("", "invalid")] {
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&attempts);
        let script = Script::default();
        let h = Harness::with_handler(
            true,
            ProjectCheckRegistry::new(),
            move |req| {
                if req.lens == Some(VerifierLens::BlindJudge) && req.member.as_str() == "judge-1-1"
                {
                    let n = counter.fetch_add(1, Ordering::SeqCst);
                    let mut outcome = clean_judge_reply(req);
                    outcome.final_text = if n == 0 { first } else { second }.to_owned();
                    return Ok(outcome);
                }
                respond(req, &script)
            },
            |_| {},
        )
        .await?;
        let run = h
            .engine
            .launch_run(
                spec(
                    &h.repo_entry.id,
                    "empty-judge",
                    "tickets: rr5",
                    Rigour::Standard,
                    None,
                ),
                Actor::Owner,
            )
            .await?;
        let card = wait_env_card(&h, &run).await?;
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(card.body.contains("Empty response"), second.is_empty());
        assert_eq!(
            card.title.contains("returned no text or MCP submission"),
            second.is_empty()
        );
        let turns = h.engine.list_turn_usage(&run, false).await?;
        let judge: Vec<_> = turns
            .iter()
            .filter(|t| t.member.as_str() == "judge-1-1")
            .collect();
        assert_eq!(judge.len(), 2);
        for (turn, text) in judge.iter().zip([first, second]) {
            if text.trim().is_empty() {
                assert!(
                    matches!(&turn.outcome, TurnStatus::Failed(reason) if reason.contains("Empty response"))
                );
            }
        }
        h.engine.shutdown().await;
    }
    Ok(())
}
