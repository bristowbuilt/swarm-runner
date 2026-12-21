//! End-to-end tests for scoped `council-2+` re-verification after a council fix lands.

use std::path::Path;

use swarm_core::controls::Actor;
use swarm_core::council::{AuditVerdict, CouncilStatus, FindingSeverity};
use swarm_core::ids::{CommitSha, MemberName, RepoId, RunId, TicketId, TreeOid};
use swarm_core::ports::{RunRootState, TurnOutcome, TurnRequest};
use swarm_core::scheduler::{
    RunSnapshot, RunState, SchedulerAction, SchedulerEvent, WorkflowScheduler,
};
use swarm_core::ticket::Ticket;
use swarm_core::types::{BudgetConfig, ModelFamily, Rigour, RoleId, UsageMetrics, VerifierLens};
use swarm_drivers::{DriverError, MockDriverExecutor};
use swarm_store::RunStore;

use crate::common::{Harness, Res, Script, WAIT, manifest_review_files, respond, spec, write};

fn section_between<'a>(text: &'a str, start: &str, end: Option<&str>) -> Option<&'a str> {
    let from = text.find(start)?;
    let tail = &text[from..];
    match end.and_then(|e| tail.find(e)) {
        Some(len) => Some(&tail[..len]),
        None => Some(tail),
    }
}

fn mock_scoped_turn(req: &TurnRequest, script: &Script) -> Result<TurnOutcome, DriverError> {
    let member = req.member.as_str();
    let ws = Path::new(&req.workspace_path);
    match (req.role, req.lens) {
        (RoleId::Builder, _) if member == "build-feature_a" || member == "build-feature_b" => {
            let id = member.trim_start_matches("build-");
            crate::support::maybe_write_scenario_test(req, ws, id)?;
            write(
                ws,
                &format!("src/{id}.rs"),
                &format!("pub fn {id}() {{}}\n"),
            )
            .map_err(|e| DriverError::Protocol(format!("fs: {e}")))?;
            let text = serde_json::json!({
                "summary": "built",
                "scenario_tests": crate::support::scenario_tests_json(id),
            })
            .to_string();
            Ok(MockDriverExecutor::completed(
                "sess-build",
                &text,
                UsageMetrics::default(),
            ))
        }
        (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => {
            let findings = if member == "judge-1-1" {
                serde_json::json!([{
                    "severity": "P1",
                    "file_path": "src/feature_a.rs",
                    "summary": "missing bounds check on input"
                }])
            } else {
                serde_json::json!([])
            };
            let text = serde_json::json!({
                "findings": findings,
                "reviewed_files": manifest_review_files(&req.prompt),
            })
            .to_string();
            Ok(MockDriverExecutor::completed(
                "sess-judge",
                &text,
                UsageMetrics::default(),
            ))
        }
        (RoleId::Verifier, Some(VerifierLens::TraceAudit)) => Ok(MockDriverExecutor::completed(
            "sess-audit",
            r#"{"verdicts":[{"finding_id":1,"verdict":"confirmed","note":"reproduced at line 10"}]}"#,
            UsageMetrics::default(),
        )),
        _ => respond(req, script),
    }
}

fn assert_scoped_council_prompts(reqs: &[TurnRequest]) -> Res<()> {
    let judges_r1: Vec<&TurnRequest> = reqs
        .iter()
        .filter(|r| {
            r.lens == Some(VerifierLens::BlindJudge) && r.member.as_str().starts_with("judge-1-")
        })
        .collect();
    let judges_r2: Vec<&TurnRequest> = reqs
        .iter()
        .filter(|r| {
            r.lens == Some(VerifierLens::BlindJudge) && r.member.as_str().starts_with("judge-2-")
        })
        .collect();
    assert_eq!(judges_r1.len(), 2);
    assert_eq!(judges_r2.len(), 2);

    for req in &judges_r1 {
        assert!(!req.prompt.contains("## Re-verification scope"));
        let files = manifest_review_files(&req.prompt);
        assert!(files.iter().any(|f| f == "src/feature_a.rs"));
        assert!(files.iter().any(|f| f == "src/feature_b.rs"));
    }

    for req in &judges_r2 {
        assert!(
            req.prompt
                .contains("## Re-verification scope (post-fix diff only)")
        );
        assert!(
            req.prompt
                .contains("### Confirmed blocking defects being verified")
        );
        assert!(req.prompt.contains("missing bounds check on input"));
        assert!(req.prompt.contains("reproduced at line 10"));

        let files = manifest_review_files(&req.prompt);
        assert_eq!(files, vec!["src/fix.txt".to_owned()]);

        let manifest_and_diff = section_between(&req.prompt, "## Changed files manifest", None)
            .ok_or("missing manifest section")?;
        assert!(manifest_and_diff.contains("src/fix.txt"));
        assert!(!manifest_and_diff.contains("src/feature_a.rs"));
        assert!(!manifest_and_diff.contains("src/feature_b.rs"));

        let lower = req.prompt.to_ascii_lowercase();
        for forbidden in [
            "judge-1-1",
            "judge-1-2",
            "audit-council-1",
            "build-feature_a",
            "build-feature_b",
            "fix-council-1",
            "claude",
            "anthropic",
            "gemini",
            "antigravity",
            "openai",
            "codex",
            "@coordinator",
        ] {
            assert!(!lower.contains(forbidden), "council-2 leaked {forbidden}");
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn council_2_scopes_diff_and_coverage_to_post_fix_commit_with_blind_prior_findings() -> Res<()>
{
    let script = Script::default();
    let h = Harness::with_handler(
        true,
        swarm_checks::ProjectCheckRegistry::new(),
        move |req| mock_scoped_turn(req, &script),
        |_| {},
    )
    .await?;
    // Explicitly set max_council_fix_rounds = 2 so this test does not depend on default Rigour::Standard cap.
    let cfg_path = h.home.join("owner-config.toml");
    let mut cfg = std::fs::read_to_string(&cfg_path)?;
    cfg.push_str("\n[budget]\nmax_council_fix_rounds = 2\n");
    std::fs::write(&cfg_path, cfg)?;

    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "scoped-council",
                "tickets: feature_a feature_b",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    let state = h.engine.wait_for_run(&run, WAIT).await?;
    if state != RunState::Completed {
        let snap = h.engine.snapshot(&run).await?;
        let msgs = h.engine.list_messages(&run, None, None).await?;
        return Err(format!(
            "expected Completed, got {state:?}; pause={:?}; decisions={:?}; msgs={msgs:?}",
            snap.pause_reason, snap.decisions
        )
        .into());
    }

    let store = RunStore::open(h.home.join("runs").join(run.as_str()).join("run.db")).await?;
    let rounds = store.list_council_rounds().await?;
    let r1 = rounds
        .iter()
        .find(|r| r.id == "council-1")
        .ok_or("missing council-1")?;
    let r2 = rounds
        .iter()
        .find(|r| r.id == "council-2")
        .ok_or("missing council-2")?;
    assert_eq!(r1.scope_base_sha, None);
    assert_eq!(r1.findings.len(), 1);
    assert_eq!(r1.findings[0].severity, FindingSeverity::P1);
    assert_eq!(r1.findings[0].audit_verdict, Some(AuditVerdict::Confirmed));
    assert_eq!(r2.scope_base_sha.as_ref(), Some(&r1.head_sha));
    assert_eq!(r2.status, CouncilStatus::Passed);
    for (judge, _) in &r2.expected_judges {
        let cov = r2
            .judge_coverage
            .get(judge)
            .ok_or_else(|| format!("missing coverage for {judge}"))?;
        assert_eq!(cov.files_to_review, vec!["src/fix.txt".to_owned()]);
        assert_eq!(cov.reviewed_files, vec!["src/fix.txt".to_owned()]);
    }

    let snap = h.engine.snapshot(&run).await?;
    assert_eq!(snap.prev_council_head.as_ref(), Some(&r1.head_sha));
    assert_eq!(snap.prev_council_findings.len(), 1);
    assert_eq!(snap.prev_council_findings[0].file_path, "src/feature_a.rs");
    assert_scoped_council_prompts(&h.mock.requests())?;

    h.engine.shutdown().await;
    Ok(())
}

#[test]
fn tickets_appended_clears_prev_council_head_and_findings() -> Res<()> {
    let base_sha = CommitSha::parse(&"1".repeat(40))?;
    let h1 = CommitSha::parse(&"2".repeat(40))?;
    let h2 = CommitSha::parse(&"3".repeat(40))?;
    let tree1 = TreeOid::parse(&"a".repeat(40))?;
    let tree2 = TreeOid::parse(&"b".repeat(40))?;

    let mut snap = RunSnapshot::new(
        RepoId::parse("repo-1")?,
        RunId::parse("run-append")?,
        Rigour::Standard,
        base_sha,
        tree1.clone(),
        vec![ModelFamily::Claude, ModelFamily::OpenAi],
        Vec::new(),
        BudgetConfig {
            max_council_fix_rounds: Some(2),
            ..BudgetConfig::default()
        },
    )?;

    let mut round = swarm_core::council::CouncilRound::new(
        "council-1".to_owned(),
        h1.clone(),
        tree1,
        0,
        2,
        vec![
            (MemberName::parse("judge-1-1")?, ModelFamily::Claude),
            (MemberName::parse("judge-1-2")?, ModelFamily::OpenAi),
        ],
        false,
    )?;
    round
        .submitted_judges
        .insert(MemberName::parse("judge-1-1")?);
    round
        .submitted_judges
        .insert(MemberName::parse("judge-1-2")?);
    round.status = CouncilStatus::Fixing;
    round.findings.push(swarm_core::council::CouncilFinding {
        id: 1,
        judge_member: MemberName::parse("judge-1-1")?,
        judge_family: ModelFamily::Claude,
        severity: FindingSeverity::P1,
        file_path: "src/a.rs".to_owned(),
        summary: "defect".to_owned(),
        auditor: Some(MemberName::parse("audit-council-1")?),
        audit_verdict: Some(AuditVerdict::Confirmed),
        audit_note: Some("real".to_owned()),
    });
    snap.council = Some(round);
    snap.state = RunState::BlindCouncil;
    snap.next_council_seq = 2;

    let actions = WorkflowScheduler::advance(
        &mut snap,
        SchedulerEvent::CouncilFixMerged {
            round_id: "council-1".to_owned(),
            run_root: RunRootState {
                run_root_head: h2,
                code_tree_oid: tree2,
                spec_file_hashes: std::collections::BTreeMap::new(),
                unreviewed_commits: 0,
                changed_file_count: 1,
            },
            check: None,
        },
    )?;
    assert!(matches!(
        actions.as_slice(),
        [SchedulerAction::RunFinalChecks { .. }]
    ));
    assert_eq!(snap.prev_council_head.as_ref(), Some(&h1));
    assert_eq!(snap.prev_council_findings.len(), 1);

    let extra_ticket = Ticket {
        id: TicketId::parse("followup")?,
        title: "Follow-up".to_owned(),
        goal: "Add more work".to_owned(),
        state: swarm_core::ticket::TicketState::WaitingDeps,
        owned_paths: vec!["src/followup.rs".to_owned()],
        depends_on: Vec::new(),
        acceptance_scenarios: Vec::new(),
        covers_requirements: Vec::new(),
        must_haves: Vec::new(),
        reference_files: Vec::new(),
        wiring: Vec::new(),
        handoff_summary: None,
        base_sha: None,
        head_sha: None,
        merged_sha: None,
        revision_count: 0,
    };
    WorkflowScheduler::advance(
        &mut snap,
        SchedulerEvent::TicketsAppended {
            tickets: vec![extra_ticket],
        },
    )?;
    assert_eq!(snap.prev_council_head, None);
    assert_eq!(snap.prev_council_findings, Vec::new());
    assert_eq!(snap.council, None);
    Ok(())
}
