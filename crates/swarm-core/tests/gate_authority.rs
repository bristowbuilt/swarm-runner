use std::collections::BTreeMap;

use swarm_core::council::{CouncilPlan, CouncilRound};
use swarm_core::error::CoreError;
use swarm_core::gates::{
    DecisionCard, DecisionKind, DecisionStatus, GateInput, OverridePolicy, ProofKind, ProofRecord,
    evaluate_completion_gate,
};
use swarm_core::ids::{CommitSha, DecisionCardId, MemberName, RunId, SpecId, TicketId, TreeOid};
use swarm_core::spec::{CriterionVerdict, RedTestEvidence, SpecRecord, SpecVerdict};
use swarm_core::ticket::{Ticket, TicketState};
use swarm_core::types::{ModelFamily, Rigour};

fn sha(ch: char) -> Result<CommitSha, CoreError> {
    CommitSha::parse(&std::iter::repeat_n(ch, 7).collect::<String>())
}

fn tree(ch: char) -> Result<TreeOid, CoreError> {
    TreeOid::parse(&std::iter::repeat_n(ch, 7).collect::<String>())
}

struct GateFixture {
    run_id: RunId,
    ticket: Ticket,
    spec: SpecRecord,
    proofs: Vec<ProofRecord>,
    council: CouncilRound,
    head_sha: CommitSha,
    code_tree: TreeOid,
}

fn locked_spec_fixture(tid: TicketId) -> Result<SpecRecord, CoreError> {
    let mut spec = SpecRecord::new_draft(
        SpecId::parse("spec-1")?,
        tid,
        1,
        MemberName::parse("spec-author-1")?,
        sha('0')?,
        &["tests/t1.rs".to_owned()],
        vec![],
    )?;
    spec.record_red_test(RedTestEvidence {
        compiled: true,
        total_tests: 1,
        failed_tests: 1,
        non_hollow: true,
        detail: "red ok".to_owned(),
    })?;
    spec.record_verdict(
        SpecVerdict {
            correctness: CriterionVerdict::Pass,
            simplicity: CriterionVerdict::Pass,
            scope_fit: CriterionVerdict::Pass,
            reviewer: MemberName::parse("spec-rev-1")?,
            reviewed_at_utc: "2026-12-15T00:00:00Z".to_owned(),
        },
        &[],
    )?;
    let mut hashes = BTreeMap::new();
    hashes.insert("tests/t1.rs".to_owned(), "abc123".to_owned());
    spec.lock(hashes)?;
    Ok(spec)
}

fn base_fixture() -> Result<GateFixture, CoreError> {
    let run_id = RunId::parse("run-auth")?;
    let tid = TicketId::parse("t1")?;
    let build_sha = sha('a')?;
    let head_sha = sha('b')?;
    let code_tree = tree('1')?;

    let ticket = Ticket {
        id: tid.clone(),
        title: "Core change".to_owned(),
        goal: "Implement feature".to_owned(),
        state: TicketState::Merged,
        owned_paths: vec!["src/core.rs".to_owned()],
        depends_on: vec![],
        base_sha: None,
        head_sha: Some(build_sha.clone()),
        merged_sha: Some(head_sha.clone()),
        revision_count: 0,
    };

    let spec = locked_spec_fixture(tid.clone())?;

    let proofs = vec![
        ProofRecord {
            ticket_id: Some(tid),
            kind: ProofKind::DiffSignoff,
            commit_sha: build_sha,
            code_tree_oid: code_tree.clone(),
            actor: MemberName::parse("diff-rev-1")?,
            passed: true,
            summary: "ok".to_owned(),
            created_at_utc: "2026-12-15T00:01:00Z".to_owned(),
        },
        ProofRecord {
            ticket_id: None,
            kind: ProofKind::FullCheck,
            commit_sha: head_sha.clone(),
            code_tree_oid: code_tree.clone(),
            actor: MemberName::parse("broker")?,
            passed: true,
            summary: "full ok".to_owned(),
            created_at_utc: "2026-12-15T00:02:00Z".to_owned(),
        },
        ProofRecord {
            ticket_id: None,
            kind: ProofKind::SpecTests,
            commit_sha: head_sha.clone(),
            code_tree_oid: code_tree.clone(),
            actor: MemberName::parse("broker")?,
            passed: true,
            summary: "spec ok".to_owned(),
            created_at_utc: "2026-12-15T00:02:01Z".to_owned(),
        },
    ];

    let mut council = CouncilRound::new(
        "council-1".to_owned(),
        head_sha.clone(),
        code_tree.clone(),
        0,
        1,
        vec![MemberName::parse("judge-1")?, MemberName::parse("judge-2")?],
        false,
    )?;
    council.record_judge_submission(
        &MemberName::parse("judge-1")?,
        &ModelFamily::Claude,
        vec![],
    )?;
    council.record_judge_submission(
        &MemberName::parse("judge-2")?,
        &ModelFamily::OpenAi,
        vec![],
    )?;

    Ok(GateFixture {
        run_id,
        ticket,
        spec,
        proofs,
        council,
        head_sha,
        code_tree,
    })
}

#[test]
fn core_gates_pass_with_proofs_and_fail_without_proofs() -> Result<(), Box<dyn std::error::Error>> {
    let f = base_fixture()?;
    let tickets = [f.ticket];
    let specs = [f.spec];

    let ok_res = evaluate_completion_gate(&GateInput {
        rigour: Rigour::Standard,
        tickets: &tickets,
        specs: &specs,
        proofs: &f.proofs,
        council: Some(&f.council),
        decisions: &[],
        required_project_checks: &[],
        current_head_sha: Some(&f.head_sha),
        current_code_tree_oid: Some(&f.code_tree),
        unreviewed_commits: &[],
        changed_file_count: 1,
        allow_cli_override: false,
    });
    assert!(ok_res.passed);
    assert_eq!(ok_res.blockers.len(), 0);

    let missing_res = evaluate_completion_gate(&GateInput {
        rigour: Rigour::Formal,
        tickets: &tickets,
        specs: &[],
        proofs: &[],
        council: None,
        decisions: &[],
        required_project_checks: &["bench".to_owned()],
        current_head_sha: Some(&f.head_sha),
        current_code_tree_oid: Some(&f.code_tree),
        unreviewed_commits: &[sha('f')?],
        changed_file_count: 1,
        allow_cli_override: false,
    });
    assert!(!missing_res.passed);
    let codes: Vec<&str> = missing_res
        .blockers
        .iter()
        .map(|b| b.code.as_str())
        .collect();
    for expected in [
        "full_check_on_head",
        "independent_ticket_signoff",
        "locked_spec_tests",
        "blind_council_passed",
        "required_project_checks",
        "no_unreviewed_commits",
    ] {
        assert!(codes.contains(&expected), "missing blocker {expected}");
    }
    assert!(
        missing_res
            .blockers
            .iter()
            .all(|b| b.override_policy == OverridePolicy::OwnerDecisionOnly)
    );
    Ok(())
}

#[test]
fn gate_overrides_require_approved_card_or_cli_flag() -> Result<(), Box<dyn std::error::Error>> {
    let f = base_fixture()?;
    let tickets = [f.ticket];
    let specs = [f.spec];

    let bad_cards = vec![
        DecisionCard {
            id: DecisionCardId::parse("dc-pending")?,
            run_id: f.run_id.clone(),
            kind: DecisionKind::GateOverride,
            gate_id: Some("full_check_on_head".to_owned()),
            title: "t".to_owned(),
            body: "b".to_owned(),
            options: vec![],
            status: DecisionStatus::Pending,
            resolution_choice: None,
            resolution_note: None,
        },
        DecisionCard {
            id: DecisionCardId::parse("dc-rejected")?,
            run_id: f.run_id.clone(),
            kind: DecisionKind::GateOverride,
            gate_id: Some("full_check_on_head".to_owned()),
            title: "t".to_owned(),
            body: "b".to_owned(),
            options: vec![],
            status: DecisionStatus::Rejected,
            resolution_choice: None,
            resolution_note: None,
        },
        DecisionCard {
            id: DecisionCardId::parse("dc-wrong-gate")?,
            run_id: f.run_id.clone(),
            kind: DecisionKind::GateOverride,
            gate_id: Some("blind_council_passed".to_owned()),
            title: "t".to_owned(),
            body: "b".to_owned(),
            options: vec![],
            status: DecisionStatus::Approved,
            resolution_choice: None,
            resolution_note: None,
        },
    ];
    let still_blocked = evaluate_completion_gate(&GateInput {
        rigour: Rigour::Fast,
        tickets: &tickets,
        specs: &specs,
        proofs: &f.proofs[..1],
        council: None,
        decisions: &bad_cards,
        required_project_checks: &[],
        current_head_sha: Some(&f.head_sha),
        current_code_tree_oid: Some(&f.code_tree),
        unreviewed_commits: &[],
        changed_file_count: 1,
        allow_cli_override: false,
    });
    assert!(!still_blocked.passed);

    let approved_card = DecisionCard {
        id: DecisionCardId::parse("dc-ok")?,
        run_id: f.run_id,
        kind: DecisionKind::GateOverride,
        gate_id: Some("full_check_on_head".to_owned()),
        title: "waive".to_owned(),
        body: "external check".to_owned(),
        options: vec![],
        status: DecisionStatus::Approved,
        resolution_choice: Some("Approve".to_owned()),
        resolution_note: Some("owner approved".to_owned()),
    };
    let overridden = evaluate_completion_gate(&GateInput {
        rigour: Rigour::Fast,
        tickets: &tickets,
        specs: &specs,
        proofs: &f.proofs[..1],
        council: None,
        decisions: &[approved_card],
        required_project_checks: &[],
        current_head_sha: Some(&f.head_sha),
        current_code_tree_oid: Some(&f.code_tree),
        unreviewed_commits: &[],
        changed_file_count: 1,
        allow_cli_override: false,
    });
    assert!(overridden.passed);
    assert_eq!(overridden.approved_overrides.len(), 1);

    let cli_overridden = evaluate_completion_gate(&GateInput {
        rigour: Rigour::Fast,
        tickets: &tickets,
        specs: &specs,
        proofs: &[],
        council: None,
        decisions: &[],
        required_project_checks: &[],
        current_head_sha: Some(&f.head_sha),
        current_code_tree_oid: Some(&f.code_tree),
        unreviewed_commits: &[],
        changed_file_count: 1,
        allow_cli_override: true,
    });
    assert!(cli_overridden.passed);
    Ok(())
}

#[test]
fn code_tree_oid_preserves_code_proofs_when_formal_head_advances()
-> Result<(), Box<dyn std::error::Error>> {
    let mut f = base_fixture()?;
    let new_formal_head = sha('e')?;
    assert_ne!(f.head_sha, new_formal_head);

    f.proofs.push(ProofRecord {
        ticket_id: None,
        kind: ProofKind::ProjectCheck("formal".to_owned()),
        commit_sha: new_formal_head.clone(),
        code_tree_oid: f.code_tree.clone(),
        actor: MemberName::parse("formal-1")?,
        passed: true,
        summary: "TLC passed".to_owned(),
        created_at_utc: "2026-12-15T00:05:00Z".to_owned(),
    });

    let res = evaluate_completion_gate(&GateInput {
        rigour: Rigour::Formal,
        tickets: &[f.ticket],
        specs: &[f.spec],
        proofs: &f.proofs,
        council: Some(&f.council),
        decisions: &[],
        required_project_checks: &[],
        current_head_sha: Some(&new_formal_head),
        current_code_tree_oid: Some(&f.code_tree),
        unreviewed_commits: &[],
        changed_file_count: 2,
        allow_cli_override: false,
    });
    assert!(res.passed, "expected code proofs to remain valid: {res:?}");
    Ok(())
}

#[test]
fn council_plan_selects_cross_family_or_degrades_gracefully()
-> Result<(), Box<dyn std::error::Error>> {
    let two = CouncilPlan::from_healthy_families(&[
        ModelFamily::Claude,
        ModelFamily::Claude,
        ModelFamily::Gemini,
    ])?;
    assert!(!two.is_degraded_single_family());
    assert_eq!(two.judge_count(), 2);

    let one = CouncilPlan::from_healthy_families(&[ModelFamily::DeepSeek, ModelFamily::DeepSeek])?;
    assert!(one.is_degraded_single_family());
    assert_eq!(one.judge_count(), 1);

    let none = CouncilPlan::from_healthy_families(&[]);
    assert!(matches!(none, Err(CoreError::InvalidConfig(_))));
    Ok(())
}
