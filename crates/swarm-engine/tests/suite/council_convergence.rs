//! Real-engine replay of a fix loop that never settles: every review confirms a new problem
//! in the file the last fix touched.

use std::path::Path;

use swarm_core::controls::Actor;
use swarm_core::council::CouncilStatus;
use swarm_core::ids::RunId;
use swarm_core::ports::{TurnOutcome, TurnRequest};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics, VerifierLens};
use swarm_drivers::{DriverError, MockDriverExecutor};

use crate::common::{Harness, Res, Script, WAIT, manifest_review_files, respond, spec, write};

fn endless_findings(
    req: &TurnRequest,
    script: &Script,
    severity: &str,
) -> Result<TurnOutcome, DriverError> {
    let member = req.member.as_str();
    let text = match (req.role, req.lens) {
        (RoleId::Builder, _) if member.starts_with("fix-") => {
            write(
                Path::new(&req.workspace_path),
                "src/filter.txt",
                &format!("patched by {member}\n"),
            )
            .map_err(|e| DriverError::Protocol(format!("fs: {e}")))?;
            r#"{"summary":"patched"}"#.to_owned()
        }
        (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => {
            let round = member.split('-').nth(1).unwrap_or_default();
            let findings = if member.ends_with("-1") {
                serde_json::json!([{
                    "severity": severity,
                    "file_path": "src/filter.txt",
                    "summary": format!("filter defect number {round}"),
                }])
            } else {
                serde_json::json!([])
            };
            serde_json::json!({
                "findings": findings,
                "reviewed_files": manifest_review_files(&req.prompt),
            })
            .to_string()
        }
        _ => return respond(req, script),
    };
    Ok(MockDriverExecutor::completed(
        &format!("sess-{member}"),
        &text,
        UsageMetrics::default(),
    ))
}

async fn run_endless(severity: &'static str) -> Res<(Harness, RunId, RunState)> {
    let script = Script::default();
    let h = Harness::with_handler(
        true,
        swarm_checks::ProjectCheckRegistry::new(),
        move |req| endless_findings(req, &script, severity),
        |_| {},
    )
    .await?;
    let request = spec(
        &h.repo_entry.id,
        "endless",
        "tickets: f1",
        Rigour::Standard,
        None,
    );
    let run = h.engine.launch_run(request, Actor::Owner).await?;
    let state = h.engine.wait_for_run(&run, WAIT).await?;
    Ok((h, run, state))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn endless_p1s_finish_after_three_fixes_and_each_fixer_sees_the_history() -> Res<()> {
    let (h, run, state) = run_endless("P1").await?;
    assert_eq!(state, RunState::Completed);
    let snap = h.engine.snapshot(&run).await?;
    assert_eq!(snap.completed_council_fix_rounds, 3);
    assert!(snap.decisions.is_empty(), "{:?}", snap.decisions);
    let rounds = h.engine.list_council_rounds(&run).await?;
    assert_eq!(rounds.len(), 4);
    let last = rounds.last().ok_or("no round")?;
    assert_eq!(last.status, CouncilStatus::Passed);
    let open = last.open_findings();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].summary, "filter defect number 4");

    let fixes: Vec<String> = h
        .requests_of(RoleId::Builder)
        .into_iter()
        .filter(|r| r.member.as_str().starts_with("fix-"))
        .map(|r| r.prompt)
        .collect();
    assert_eq!(fixes.len(), 3);
    assert!(!fixes[0].contains("earlier fix rounds"));
    assert!(!fixes[0].contains("Failing again"));
    assert!(fixes[1].contains("filter defect number 1"));
    assert!(fixes[2].contains("filter defect number 1"));
    assert!(fixes[2].contains("filter defect number 2"));
    for prompt in &fixes[1..] {
        assert!(prompt.contains("## Failing again after a fix\n- `src/filter.txt`"));
        assert!(!prompt.contains("judge-"), "judges stay anonymous");
    }
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn endless_p0s_stop_for_the_owner_after_three_fixes() -> Res<()> {
    let (h, run, state) = run_endless("P0").await?;
    assert_eq!(state, RunState::Paused);
    let snap = h.engine.snapshot(&run).await?;
    assert_eq!(snap.completed_council_fix_rounds, 3);
    let card = snap.pending_card().ok_or("no card")?;
    assert!(!card.options.iter().any(|o| o.contains("Fix Round")));
    h.engine.shutdown().await;
    Ok(())
}
