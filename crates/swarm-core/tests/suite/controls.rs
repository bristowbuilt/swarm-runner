//! Pure scheduler tests for runtime controls: step re-runs (passed, failed, refused),
//! model reassignment while paused, and environment-fault card choices (waive, reassign,
//! proceed without judge).

use swarm_core::controls::{ModelReassignment, ModelTarget};
use swarm_core::council::{CouncilOutcome, CouncilStatus, FindingSeverity};
use swarm_core::gates::{DecisionKind, DecisionStatus, ProofKind};
use swarm_core::ports::{CheckStatus, TurnStatus};
use swarm_core::scheduler::{RunState, SchedulerAction, SchedulerEvent, WorkflowScheduler};
use swarm_core::ticket::TicketState;
use swarm_core::types::{ModelFamily, Rigour, RoleId};

use crate::support::{
    R, adv, finding, launch, member, resolve, sha, snapshot, ticket, tid, tree, two_families,
};

fn reassignment(
    target: ModelTarget,
    provider: &str,
    model: &str,
    family: ModelFamily,
    override_rule: Option<&str>,
) -> ModelReassignment {
    ModelReassignment {
        target,
        driver: swarm_core::ports::DriverKind::PiRpc,
        provider: provider.to_owned(),
        model: model.to_owned(),
        family,
        family_rule_override: override_rule.map(str::to_owned),
        actor: "owner".to_owned(),
        reason: None,
        created_at_utc: "2026-12-17T00:00:00Z".to_owned(),
    }
}

#[test]
fn rerun_is_refused_on_terminal_runs_open_cards_and_merged_tickets() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/*"], &[])?])?;
    adv(
        &mut snap,
        SchedulerEvent::BuilderCommitted {
            ticket_id: tid("t1")?,
            builder: member("build-t1")?,
            commit_sha: sha('1')?,
        },
    )?;
    // Fast check fails with MissingTool -> opens environment-fault card on proof-2 (proof-1 is baseline).
    adv(
        &mut snap,
        SchedulerEvent::FastCheckCompleted {
            ticket_id: tid("t1")?,
            commit_sha: sha('1')?,
            code_tree_oid: tree('1')?,
            actor: member("hub")?,
            status: CheckStatus::MissingTool,
            summary: "cargo: not found".to_owned(),
            output: None,
            duration_ms: 1,
            env_keys: Vec::new(),
            timestamp_utc: "2026-12-17T00:00:00Z".to_owned(),
        },
    )?;
    let card_id = snap.decisions[0].id.clone();
    // Re-running while an owner card is open must be refused naming the card.
    let err = WorkflowScheduler::advance(
        &mut snap,
        SchedulerEvent::StepRerunRequested {
            step_id: "proof-2".to_owned(),
            actor: "owner".to_owned(),
            inflight: Vec::new(),
        },
    )
    .err()
    .ok_or("expected open-card refusal")?;
    assert!(
        err.to_string().contains(card_id.as_str()),
        "error must name open card: {err}"
    );
    // Reassigning while paused succeeds immediately and is stored in the snapshot.
    adv(
        &mut snap,
        SchedulerEvent::ModelReassigned {
            reassignment: reassignment(
                ModelTarget::Role(RoleId::Builder),
                "google",
                "gemini-flash",
                ModelFamily::Gemini,
                None,
            ),
            inflight: Vec::new(),
        },
    )?;
    assert_eq!(snap.model_reassignments.len(), 1);
    assert_eq!(snap.state, RunState::Paused);

    // Approve card -> re-runs proof-2, then pass fast check (proof-3), sign off, and merge t1.
    let actions = resolve(&mut snap, &card_id, DecisionStatus::Approved, None)?;
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, SchedulerAction::RunFastCheck { .. }))
    );
    adv(
        &mut snap,
        SchedulerEvent::FastCheckCompleted {
            ticket_id: tid("t1")?,
            commit_sha: sha('1')?,
            code_tree_oid: tree('1')?,
            actor: member("hub")?,
            status: CheckStatus::Passed,
            summary: "ok".to_owned(),
            output: None,
            duration_ms: 1,
            env_keys: Vec::new(),
            timestamp_utc: "2026-12-17T00:00:01Z".to_owned(),
        },
    )?;
    // Re-running a passed fast check while ticket is in DiffReview reverts ticket to Building
    // and emits an uncached RunFastCheck.
    let rerun = adv(
        &mut snap,
        SchedulerEvent::StepRerunRequested {
            step_id: "proof-3".to_owned(),
            actor: "owner".to_owned(),
            inflight: Vec::new(),
        },
    )?;
    assert_eq!(snap.tickets[0].state, TicketState::Building);
    assert!(matches!(
        rerun.as_slice(),
        [SchedulerAction::RunFastCheck { uncached: true, .. }]
    ));
    // Re-running a step on a cancelled (terminal) run is refused.
    adv(
        &mut snap,
        SchedulerEvent::OwnerCancelled {
            actor: "owner".to_owned(),
        },
    )?;
    let err = WorkflowScheduler::advance(
        &mut snap,
        SchedulerEvent::StepRerunRequested {
            step_id: "proof-3".to_owned(),
            actor: "owner".to_owned(),
            inflight: Vec::new(),
        },
    )
    .err()
    .ok_or("expected terminal refusal")?;
    assert!(err.to_string().contains("terminal"), "{err}");
    Ok(())
}

#[test]
fn environment_fault_card_choices_waive_and_proceed_without_judge_enforce_rules() -> R {
    let mut snap = snapshot(Rigour::Standard, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/*"], &[])?])?;
    adv(
        &mut snap,
        SchedulerEvent::BuilderCommitted {
            ticket_id: tid("t1")?,
            builder: member("build-t1")?,
            commit_sha: sha('1')?,
        },
    )?;
    adv(
        &mut snap,
        SchedulerEvent::FastCheckCompleted {
            ticket_id: tid("t1")?,
            commit_sha: sha('1')?,
            code_tree_oid: tree('1')?,
            actor: member("hub")?,
            status: CheckStatus::Passed,
            summary: "ok".to_owned(),
            output: None,
            duration_ms: 1,
            env_keys: Vec::new(),
            timestamp_utc: "2026-12-17T00:00:00Z".to_owned(),
        },
    )?;
    adv(
        &mut snap,
        SchedulerEvent::MergeCompleted {
            ticket_id: tid("t1")?,
            merged_sha: sha('2')?,
            run_root: swarm_core::ports::RunRootState {
                run_root_head: sha('2')?,
                code_tree_oid: tree('2')?,
                unreviewed_commits: 0,
                changed_file_count: 1,
                spec_file_hashes: std::collections::BTreeMap::new(),
            },
            check: None,
        },
    )?;
    // FullCheck hits MissingTool -> EnvironmentFault card offers "Waive Check".
    adv(
        &mut snap,
        SchedulerEvent::FinalChecksCompleted {
            results: vec![swarm_core::scheduler::FinalCheckOutcome {
                kind: ProofKind::FullCheck,
                commit_sha: sha('2')?,
                new_run_root_head: None,
                code_tree_oid: tree('2')?,
                actor: member("hub")?,
                status: CheckStatus::MissingTool,
                summary: "tool missing".to_owned(),
                output: None,
                duration_ms: 1,
                env_keys: Vec::new(),
                failure_signature: None,
                timestamp_utc: "2026-12-17T00:00:01Z".to_owned(),
            }],
        },
    )?;
    let env_card = snap.decisions[0].clone();
    assert!(env_card.options.iter().any(|o| o == "Waive Check"));
    // Waive it -> creates an Approved GateOverride card and starts BlindCouncil.
    let actions = adv(
        &mut snap,
        SchedulerEvent::DecisionResolved {
            card_id: env_card.id,
            status: DecisionStatus::Approved,
            choice: Some("waive".to_owned()),
            note: Some("tool unavailable on laptop".to_owned()),
            new_max_cost_usd: None,
            new_max_turns_per_worker: None,
            reassignment: None,
            drop_judge: None,
            actor: "owner".to_owned(),
        },
    )?;
    assert!(
        snap.decisions.iter().any(|c| {
            c.kind == DecisionKind::GateOverride
                && c.status == DecisionStatus::Approved
                && c.gate_id.as_deref() == Some("full_check_on_head")
        }),
        "waive must route through GateOverride"
    );
    assert!(matches!(
        actions.as_slice(),
        [
            SchedulerAction::ResumeRun,
            SchedulerAction::StartBlindCouncil { .. }
        ]
    ));
    let round_id = snap.council.as_ref().ok_or("no council")?.id.clone();
    // Judge 1 submits clean; judge 2 fails on quota.
    adv(
        &mut snap,
        SchedulerEvent::CouncilJudgeSubmitted {
            round_id: round_id.clone(),
            judge: member("judge-1-1")?,
            judge_family: ModelFamily::Claude,
            findings: vec![finding(FindingSeverity::P2, "src/a.rs")],
            coverage: Some(swarm_core::council::ReviewCoverage::default()),
        },
    )?;
    let judge2_step = SchedulerAction::StartBlindCouncil {
        round_id: round_id.clone(),
        plan: swarm_core::council::CouncilPlan::TwoJudgeCrossFamily(
            ModelFamily::Claude,
            ModelFamily::Gemini,
        ),
        judges: vec![(member("judge-1-2")?, ModelFamily::Gemini)],
        head_sha: sha('2')?,
        code_tree_oid: tree('2')?,
        followup: None,
    };
    adv(
        &mut snap,
        SchedulerEvent::TurnFailed {
            member: member("judge-1-2")?,
            step: "turn-9".to_owned(),
            model: "google/gemini-pro".to_owned(),
            status: TurnStatus::QuotaExhausted,
            error: "quota".to_owned(),
            rerun: judge2_step,
        },
    )?;
    let judge_card = snap.pending_card().ok_or("no judge card")?.clone();
    assert!(
        judge_card
            .options
            .iter()
            .any(|o| o == "Proceed Without Judge")
    );
    assert!(judge_card.options.iter().any(|o| o == "Reassign & Re-run"));

    // Proceeding without judge-1-2 leaves 1 judge (already submitted), records reduced council,
    // and completes the run with full_check_on_head waived.
    let done = adv(
        &mut snap,
        SchedulerEvent::DecisionResolved {
            card_id: judge_card.id,
            status: DecisionStatus::Approved,
            choice: Some("proceed_without_judge".to_owned()),
            note: Some("gemini out of quota".to_owned()),
            new_max_cost_usd: None,
            new_max_turns_per_worker: None,
            reassignment: None,
            drop_judge: None,
            actor: "owner".to_owned(),
        },
    )?;
    assert_eq!(snap.state, RunState::Completed);
    let round = snap.council.as_ref().ok_or("no council")?;
    assert_eq!(round.status, CouncilStatus::Passed);
    assert!(round.is_reduced());
    assert_eq!(round.dropped_judges.len(), 1);
    assert_eq!(
        round.evaluate(),
        CouncilOutcome::Passed {
            degraded_single_family: true,
            reduced_council: true,
        }
    );
    assert_eq!(snap.reduced_councils.len(), 1);
    assert!(matches!(
        done.last(),
        Some(SchedulerAction::CompleteRun { waived_gates })
            if waived_gates.iter().any(|g| g == "full_check_on_head")
    ));
    Ok(())
}

#[test]
fn step_reruns_prunes_obsolete_entries_and_caps_size() -> R {
    let mut snap = snapshot(Rigour::Formal, &two_families(), &[])?;
    let t1 = ticket("t1", &["src/a.rs"], &[])?;
    adv(
        &mut snap,
        SchedulerEvent::StepRecorded {
            step: "turn-1".to_owned(),
            action: SchedulerAction::WakeCoordinatorKickoff {
                draft: vec![t1.clone()],
                feedback: None,
            },
        },
    )?;
    assert!(snap.step_reruns.contains_key("turn-1"));
    launch(&mut snap, vec![t1])?;
    assert!(
        !snap.step_reruns.contains_key("turn-1"),
        "kickoff draft must be pruned once Planning finishes"
    );
    for i in 2..80 {
        adv(
            &mut snap,
            SchedulerEvent::StepRecorded {
                step: format!("turn-{i}"),
                action: SchedulerAction::DispatchSpecAuthor {
                    ticket_id: tid("t1")?,
                },
            },
        )?;
    }
    assert!(
        snap.step_reruns.len() <= 64,
        "len={}",
        snap.step_reruns.len()
    );
    adv(
        &mut snap,
        SchedulerEvent::OwnerCancelled {
            actor: "owner".to_owned(),
        },
    )?;
    assert!(snap.step_reruns.is_empty());
    Ok(())
}

#[test]
fn spec_review_fault_replaces_stale_followup_and_preserves_round_zero() -> R {
    use swarm_core::ports::TurnStatus;
    use swarm_core::scheduler::DiffReviewFollowup;
    use swarm_core::types::VerifierLens;

    let mut snap = snapshot(Rigour::Formal, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    adv(
        &mut snap,
        SchedulerEvent::SpecSubmitted {
            ticket_id: tid("t1")?,
            spec_id: swarm_core::ids::SpecId::parse("spec-t1-v1")?,
            author: member("spec-t1")?,
            commit_sha: sha('1')?,
            test_paths: vec!["tests/a.rs".to_owned()],
            non_goals: Vec::new(),
        },
    )?;
    adv(
        &mut snap,
        SchedulerEvent::RedTestEvaluated {
            ticket_id: tid("t1")?,
            spec_id: swarm_core::ids::SpecId::parse("spec-t1-v1")?,
            evidence: swarm_core::spec::RedTestEvidence {
                compiled: true,
                total_tests: 1,
                failed_tests: 1,
                non_hollow: true,
                detail: "red".to_owned(),
            },
            check: None,
        },
    )?;
    let stale_act = SchedulerAction::DispatchVerifier {
        ticket_id: tid("t1")?,
        lens: VerifierLens::SpecReview,
        commit_sha: sha('1')?,
        followup: None,
    };
    let fresh_act = SchedulerAction::DispatchVerifier {
        ticket_id: tid("t1")?,
        lens: VerifierLens::SpecReview,
        commit_sha: sha('1')?,
        followup: Some(DiffReviewFollowup {
            covered_files: vec!["tests/a.rs".to_owned()],
            followup_round: 0,
        }),
    };
    let card = crate::support::opened_card(&adv(
        &mut snap,
        SchedulerEvent::TurnFailed {
            member: member("specrev-t1")?,
            step: "turn-90".to_owned(),
            model: "anthropic/sonnet".to_owned(),
            status: TurnStatus::TimedOut,
            error: "timeout 1".to_owned(),
            rerun: stale_act,
        },
    )?)?;
    adv(
        &mut snap,
        SchedulerEvent::TurnFailed {
            member: member("specrev-t1")?,
            step: "turn-90".to_owned(),
            model: "anthropic/sonnet".to_owned(),
            status: TurnStatus::TimedOut,
            error: "timeout 2".to_owned(),
            rerun: fresh_act.clone(),
        },
    )?;
    let actions = crate::support::resolve(&mut snap, &card, DecisionStatus::Approved, None)?;
    assert!(
        actions.contains(&fresh_act),
        "updated SpecReview followup must replace stale rerun: {actions:?}"
    );
    Ok(())
}

#[test]
fn stale_duplicate_turn_fault_after_card_approval_is_refused() -> R {
    let mut snap = snapshot(Rigour::Standard, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    crate::support::finish_ticket(&mut snap, "t1", "unused", '1')?;
    crate::support::pass_final_checks(&mut snap)?;
    let rid = snap.council.as_ref().ok_or("c")?.id.clone();
    let judges = snap.council.as_ref().ok_or("c")?.expected_judges.clone();
    let head = snap.run_root_head.clone().ok_or("head")?;
    let tree_oid = snap.code_tree_oid.clone().ok_or("tree")?;
    let mk_act = |idx: usize| SchedulerAction::StartBlindCouncil {
        round_id: rid.clone(),
        plan: swarm_core::council::CouncilPlan::TwoJudgeCrossFamily(
            ModelFamily::Claude,
            ModelFamily::Gemini,
        ),
        judges: vec![judges[idx].clone()],
        head_sha: head.clone(),
        code_tree_oid: tree_oid.clone(),
        followup: None,
    };
    let (j0_act, j1_act) = (mk_act(0), mk_act(1));
    let fail = |idx: usize, step: &str, act: SchedulerAction| SchedulerEvent::TurnFailed {
        member: judges[idx].0.clone(),
        step: step.to_owned(),
        model: "a/b".to_owned(),
        status: TurnStatus::TimedOut,
        error: "timeout".to_owned(),
        rerun: act,
    };
    adv(&mut snap, fail(0, "turn-90", j0_act.clone()))?;
    adv(&mut snap, fail(1, "turn-91", j1_act))?;
    let card_id = snap.pending_card().ok_or("card")?.id.clone();
    resolve(&mut snap, &card_id, DecisionStatus::Approved, None)?;
    assert!(
        adv(&mut snap, fail(0, "turn-90", j0_act)).is_err(),
        "stale duplicate fault for already-resolved turn-90 must be refused"
    );
    assert!(snap.pending_card().is_none());
    Ok(())
}
