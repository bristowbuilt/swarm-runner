use std::collections::BTreeMap;

use swarm_core::error::CoreError;
use swarm_core::gates::{DecisionKind, ProofKind};
use swarm_core::ids::{RepoId, RunId, SpecId};
use swarm_core::ports::{CheckStatus, TurnStatus};
use swarm_core::scheduler::{
    CoordinatorException, PauseReason, RunSnapshot, RunState, SchedulerAction, SchedulerEvent,
};
use swarm_core::ticket::TicketState;
use swarm_core::types::{BudgetConfig, ModelFamily, Rigour, VerifierLens};

use crate::support::{
    R, SPEC_AUTHOR, adv, commit, fast_check, final_check, finish_ticket, launch, lock_spec, member,
    no_coordinator_wake, opened_card, pass_final_checks, sha, signoff, snapshot, three_families,
    ticket, tid, tree, two_families,
};

#[test]
fn tweak_happy_path_completes_without_coordinator_turns() -> R {
    let mut snap = snapshot(Rigour::Tweak, &[ModelFamily::Claude], &[])?;
    let launched = launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    assert_eq!(
        launched,
        vec![SchedulerAction::DispatchBuilder {
            ticket_id: tid("t1")?
        }]
    );
    commit(&mut snap, "t1", 'a')?;
    let queued = fast_check(&mut snap, "t1", 'a', CheckStatus::Passed)?;
    assert_eq!(
        queued,
        vec![SchedulerAction::EnqueueMerge {
            ticket_id: tid("t1")?,
            commit_sha: sha('a')?,
        }]
    );
    let merged = crate::support::merge_with(&mut snap, "t1", 'b', 0, &BTreeMap::new())?;
    assert!(matches!(
        merged.as_slice(),
        [SchedulerAction::RunFinalChecks { .. }]
    ));
    let done = final_check(&mut snap, ProofKind::FullCheck, CheckStatus::Passed)?;
    assert_eq!(
        done,
        vec![SchedulerAction::CompleteRun {
            waived_gates: vec![]
        }]
    );
    assert_eq!(snap.state, RunState::Completed);
    assert!(no_coordinator_wake(&launched) && no_coordinator_wake(&done));
    Ok(())
}

#[test]
fn fast_happy_path_requires_diff_review_then_completes() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &["bench"])?;
    launch(&mut snap, vec![ticket("t1", &["src/b.rs"], &[])?])?;
    commit(&mut snap, "t1", 'c')?;
    fast_check(&mut snap, "t1", 'c', CheckStatus::Passed)?;
    assert_eq!(snap.tickets[0].state, TicketState::DiffReview);
    finish_merge_after_review(&mut snap)?;
    assert_eq!(snap.state, RunState::FinalVerification);
    let done = pass_final_checks(&mut snap)?;
    assert_eq!(
        done,
        vec![SchedulerAction::CompleteRun {
            waived_gates: vec![]
        }]
    );
    Ok(())
}

fn finish_merge_after_review(snap: &mut RunSnapshot) -> R {
    signoff(snap, "t1", 'c', true)?;
    crate::support::merge_with(snap, "t1", 'd', 0, &BTreeMap::new())?;
    Ok(())
}

#[test]
fn standard_batch_council_dag_builds_directly_merges_and_runs_multi_family_council() -> R {
    let mut snap = snapshot(Rigour::Standard, &three_families(), &[])?;
    let baseline = adv(
        &mut snap,
        SchedulerEvent::RunLaunched {
            pre_split_tickets: None,
        },
    )?;
    assert_eq!(
        baseline,
        vec![SchedulerAction::RunBaselineCheck {
            head_sha: sha('0')?,
            code_tree_oid: tree('0')?,
            uncached: false,
        }]
    );
    let kickoff = adv(
        &mut snap,
        SchedulerEvent::BaselineChecked {
            commit_sha: sha('0')?,
            code_tree_oid: tree('0')?,
            actor: member("broker")?,
            status: CheckStatus::Passed,
            summary: "baseline ok".to_owned(),
            output: None,
            duration_ms: 0,
            env_keys: Vec::new(),
            failure_signature: None,
            timestamp_utc: crate::support::TS.to_owned(),
        },
    )?;
    assert_eq!(kickoff, vec![SchedulerAction::kickoff()]);
    let planned = adv(
        &mut snap,
        SchedulerEvent::PlanSubmitted {
            tickets: vec![
                ticket("t1", &["src/core.rs"], &[])?,
                ticket("t2", &["src/core.rs", "src/ext.rs"], &["t1"])?,
            ],
        },
    )?;
    assert!(no_coordinator_wake(&planned));
    assert_eq!(
        planned,
        vec![SchedulerAction::DispatchBuilder {
            ticket_id: tid("t1")?
        }]
    );
    assert_eq!(snap.tickets[0].state, TicketState::Building);
    assert_eq!(snap.tickets[0].base_sha, Some(sha('0')?));
    assert_eq!(snap.tickets[1].state, TicketState::WaitingDeps);

    commit(&mut snap, "t1", '1')?;
    let rev = fast_check(&mut snap, "t1", '1', CheckStatus::Passed)?;
    assert_eq!(snap.tickets[0].state, TicketState::DiffReview);
    let expect_rev = SchedulerAction::DispatchVerifier {
        ticket_id: tid("t1")?,
        lens: VerifierLens::DiffReview,
        commit_sha: sha('1')?,
        followup: None,
    };
    assert_eq!(rev, vec![expect_rev]);
    signoff(&mut snap, "t1", '1', true)?;
    crate::support::merge_with(&mut snap, "t1", '1', 0, &BTreeMap::new())?;
    assert_eq!(snap.tickets[1].state, TicketState::Building);
    assert_eq!(snap.tickets[1].base_sha, Some(sha('1')?));

    commit(&mut snap, "t2", '2')?;
    let queued = fast_check(&mut snap, "t2", '2', CheckStatus::Passed)?;
    let expect_merge = SchedulerAction::EnqueueMerge {
        ticket_id: tid("t2")?,
        commit_sha: sha('2')?,
    };
    assert_eq!(queued, vec![expect_merge]);
    crate::support::merge_with(&mut snap, "t2", '2', 0, &BTreeMap::new())?;
    assert_eq!(snap.state, RunState::FinalVerification);
    let council = pass_final_checks(&mut snap)?;
    let Some(SchedulerAction::StartBlindCouncil { judges, .. }) = council.first() else {
        return Err(format!("expected StartBlindCouncil, got {council:?}").into());
    };
    let names: Vec<&str> = judges.iter().map(|(m, _)| m.as_str()).collect();
    assert_eq!(names, vec!["judge-1-1", "judge-1-2", "judge-1-3"]);
    crate::support::judge(&mut snap, 0, vec![])?;
    crate::support::judge(&mut snap, 1, vec![])?;
    let done = crate::support::judge(&mut snap, 2, vec![])?;
    assert_eq!(
        done,
        vec![SchedulerAction::CompleteRun {
            waived_gates: vec![]
        }]
    );
    Ok(())
}

#[test]
fn formal_dag_promotes_dependents_through_locked_specs_and_ticket_reviews() -> R {
    let mut snap = snapshot(Rigour::Formal, &two_families(), &[])?;
    let planned = launch(
        &mut snap,
        vec![
            ticket("t1", &["src/core.rs"], &[])?,
            ticket("t2", &["src/core.rs", "src/ext.rs"], &["t1"])?,
        ],
    )?;
    assert!(no_coordinator_wake(&planned));
    assert_eq!(snap.tickets[0].state, TicketState::SpecAuthoring);
    assert_eq!(snap.tickets[1].state, TicketState::WaitingDeps);

    finish_ticket(&mut snap, "t1", "spec-1", '1')?;
    assert_eq!(snap.tickets[1].state, TicketState::SpecAuthoring);
    assert_eq!(snap.tickets[1].base_sha, Some(sha('1')?));

    finish_ticket(&mut snap, "t2", "spec-2", '2')?;
    assert_eq!(snap.state, RunState::FinalVerification);
    let council = pass_final_checks(&mut snap)?;
    let Some(SchedulerAction::StartBlindCouncil { judges, .. }) = council.first() else {
        return Err(format!("expected StartBlindCouncil, got {council:?}").into());
    };
    let names: Vec<&str> = judges.iter().map(|(m, _)| m.as_str()).collect();
    assert_eq!(names, vec!["judge-1-1", "judge-1-2"]);
    crate::support::judge(&mut snap, 0, vec![])?;
    let done = crate::support::judge(&mut snap, 1, vec![])?;
    assert_eq!(
        done,
        vec![SchedulerAction::CompleteRun {
            waived_gates: vec![]
        }]
    );
    Ok(())
}

#[test]
fn plan_submission_sanitizes_smuggled_ticket_progress() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    let mut smuggled = ticket("t1", &["src/a.rs"], &[])?;
    smuggled.state = TicketState::Merged;
    smuggled.head_sha = Some(sha('e')?);
    smuggled.merged_sha = Some(sha('e')?);
    smuggled.revision_count = 9;
    launch(&mut snap, vec![smuggled])?;
    let t = &snap.tickets[0];
    assert_eq!(t.state, TicketState::Building);
    assert_eq!((t.head_sha.clone(), t.merged_sha.clone()), (None, None));
    assert_eq!(t.revision_count, 0);
    assert_eq!(snap.state, RunState::Running);
    Ok(())
}

#[test]
fn launch_requires_a_healthy_family_for_council_rigours() -> R {
    let make = |rigour| {
        RunSnapshot::new(
            RepoId::parse("repo-1")?,
            RunId::parse("run-1")?,
            rigour,
            sha('0')?,
            tree('0')?,
            vec![],
            vec![],
            BudgetConfig::default(),
        )
    };
    assert!(matches!(
        make(Rigour::Standard),
        Err(CoreError::InvalidConfig(_))
    ));
    let fast = make(Rigour::Fast)?;
    assert_eq!(fast.run_root_head, Some(sha('0')?));
    assert_eq!(fast.code_tree_oid, Some(tree('0')?));
    Ok(())
}

#[test]
fn stale_commits_and_wrong_builders_are_rejected() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    commit(&mut snap, "t1", 'a')?;
    assert!(matches!(
        fast_check(&mut snap, "t1", 'b', CheckStatus::Passed),
        Err(CoreError::InvalidTransition { .. })
    ));
    fast_check(&mut snap, "t1", 'a', CheckStatus::Passed)?;
    assert!(matches!(
        signoff(&mut snap, "t1", 'b', true),
        Err(CoreError::InvalidTransition { .. })
    ));
    let wrong_builder = adv(
        &mut snap,
        SchedulerEvent::DiffSignoffSubmitted {
            ticket_id: tid("t1")?,
            reviewer: member("diff-rev-1")?,
            builder: member("someone-else")?,
            commit_sha: sha('a')?,
            code_tree_oid: tree('a')?,
            approved: true,
            summary: "lgtm".to_owned(),
            timestamp_utc: crate::support::TS.to_owned(),
        },
    );
    assert!(matches!(
        wrong_builder,
        Err(CoreError::InvalidTransition { .. })
    ));
    assert_eq!(snap.tickets[0].state, TicketState::DiffReview);
    Ok(())
}

#[test]
fn spec_author_cannot_commit_as_builder_and_duplicate_spec_ids_are_atomic() -> R {
    let mut snap = snapshot(Rigour::Formal, &two_families(), &[])?;
    launch(
        &mut snap,
        vec![
            ticket("t1", &["src/a.rs"], &[])?,
            ticket("t2", &["src/b.rs"], &[])?,
        ],
    )?;
    lock_spec(&mut snap, "t1", "spec-1")?;
    let before = snap.clone();
    let dup = adv(
        &mut snap,
        SchedulerEvent::SpecSubmitted {
            ticket_id: tid("t2")?,
            spec_id: SpecId::parse("spec-1")?,
            author: member("spec-author-2")?,
            commit_sha: sha('6')?,
            test_paths: vec!["tests/t2_spec.rs".to_owned()],
            non_goals: vec![],
        },
    );
    assert!(matches!(dup, Err(CoreError::InvalidConfig(_))));
    assert_eq!(snap, before, "rejected SpecSubmitted must not mutate state");

    let by_author = adv(
        &mut snap,
        SchedulerEvent::BuilderCommitted {
            ticket_id: tid("t1")?,
            builder: member(SPEC_AUTHOR)?,
            commit_sha: sha('a')?,
            handoff_summary: None,
        },
    );
    assert!(matches!(by_author, Err(CoreError::RoleConflict { .. })));
    assert_eq!(
        snap, before,
        "rejected BuilderCommitted must not mutate state"
    );
    Ok(())
}

#[test]
fn missing_tool_pauses_on_an_environment_card_instead_of_bouncing_builder() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    commit(&mut snap, "t1", 'a')?;
    let before = snap.state;
    let actions = fast_check(&mut snap, "t1", 'a', CheckStatus::MissingTool)?;
    let card = opened_card(&actions)?;
    assert!(no_coordinator_wake(&actions), "{actions:?}");
    assert_eq!(snap.state, RunState::Paused);
    assert_eq!(snap.pause_reason, Some(PauseReason::EnvironmentFault));
    let opened = snap
        .decisions
        .iter()
        .find(|c| c.id == card)
        .ok_or("no card")?;
    assert_eq!(opened.kind, DecisionKind::EnvironmentFault);
    assert!(opened.title.contains("fast_check:t1"), "{}", opened.title);
    assert_eq!(snap.tickets[0].revision_count, 0);
    assert_eq!(snap.tickets[0].state, TicketState::Building);
    assert_eq!(
        snap.proofs.last().map(|p| p.status),
        Some(CheckStatus::MissingTool)
    );

    crate::controls::approve_choice(&mut snap, &card, "Approve & Re-run")?;
    assert_eq!(snap.state, before);
    let bounced = fast_check(&mut snap, "t1", 'a', CheckStatus::Failed)?;
    assert_eq!(
        bounced,
        vec![SchedulerAction::DispatchBuilder {
            ticket_id: tid("t1")?
        }]
    );
    assert_eq!(snap.tickets[0].revision_count, 1);
    Ok(())
}

#[test]
fn final_check_environment_failure_pauses_and_approval_resumes_verification() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut snap, "t1", "unused", '1')?;
    let actions = final_check(
        &mut snap,
        ProofKind::FullCheck,
        CheckStatus::EnvironmentFailure,
    )?;
    let card = opened_card(&actions)?;
    assert!(no_coordinator_wake(&actions), "{actions:?}");
    assert_eq!(snap.pause_reason, Some(PauseReason::EnvironmentFault));
    crate::controls::approve_choice(&mut snap, &card, "Approve & Re-run")?;
    assert_eq!(snap.state, RunState::FinalVerification);
    Ok(())
}

#[test]
fn failed_turn_opens_one_environment_card_and_never_a_second() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    let builder = member("build-t1")?;
    let t1 = tid("t1")?;
    let failed = |status: TurnStatus| SchedulerEvent::TurnFailed {
        member: builder.clone(),
        step: "turn-3".to_owned(),
        model: "google/gemini-pro".to_owned(),
        status,
        error: "Individual quota reached.".to_owned(),
        rerun: SchedulerAction::DispatchBuilder {
            ticket_id: t1.clone(),
        },
    };
    assert!(adv(&mut snap, failed(TurnStatus::Completed)).is_err());
    let card = opened_card(&adv(&mut snap, failed(TurnStatus::QuotaExhausted))?)?;
    let opened = snap
        .decisions
        .iter()
        .find(|c| c.id == card)
        .ok_or("no card")?;
    assert!(opened.title.contains("quota") && opened.title.contains("turn-3"));
    assert!(opened.body.contains("Individual quota reached."));
    assert_eq!(snap.tickets[0].revision_count, 0);
    assert_eq!(adv(&mut snap, failed(TurnStatus::Stalled))?, vec![]);
    assert_eq!(snap.decisions.len(), 1);
    Ok(())
}

#[test]
fn failed_final_check_stays_in_verification_and_appended_ticket_recovers() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &["bench"])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut snap, "t1", "unused", '1')?;
    let failed = final_check(&mut snap, ProofKind::FullCheck, CheckStatus::Failed)?;
    assert!(matches!(
        failed.as_slice(),
        [SchedulerAction::WakeCoordinatorException(
            CoordinatorException::FinalCheckFailed { .. }
        )]
    ));
    assert_eq!(snap.state, RunState::FinalVerification);
    // A concurrent final check finishing after the failure is still accepted.
    let parallel = final_check(
        &mut snap,
        ProofKind::ProjectCheck("bench".to_owned()),
        CheckStatus::Passed,
    )?;
    assert_eq!(parallel, Vec::new());

    // Stale tree is rejected outright.
    let stale = adv(
        &mut snap,
        SchedulerEvent::FinalChecksCompleted {
            results: vec![swarm_core::scheduler::FinalCheckOutcome {
                kind: ProofKind::FullCheck,
                commit_sha: sha('9')?,
                new_run_root_head: None,
                code_tree_oid: tree('9')?,
                actor: member("broker")?,
                status: CheckStatus::Passed,
                summary: "stale".to_owned(),
                output: None,
                duration_ms: 0,
                env_keys: Vec::new(),
                failure_signature: None,
                timestamp_utc: crate::support::TS.to_owned(),
            }],
        },
    );
    assert!(matches!(stale, Err(CoreError::InvalidTransition { .. })));

    let appended = adv(
        &mut snap,
        SchedulerEvent::TicketsAppended {
            tickets: vec![ticket("fix-1", &["src/a.rs"], &[])?],
        },
    )?;
    assert_eq!(
        appended,
        vec![SchedulerAction::DispatchBuilder {
            ticket_id: tid("fix-1")?
        }]
    );
    assert_eq!(snap.state, RunState::Running);
    assert_eq!(snap.tickets[1].base_sha, Some(sha('1')?));

    finish_ticket(&mut snap, "fix-1", "unused", '2')?;
    assert_eq!(snap.state, RunState::FinalVerification);
    let done = pass_final_checks(&mut snap)?;
    assert_eq!(
        done,
        vec![SchedulerAction::CompleteRun {
            waived_gates: vec![]
        }]
    );
    Ok(())
}
