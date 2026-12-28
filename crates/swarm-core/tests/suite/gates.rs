use std::collections::BTreeMap;

use swarm_core::council::CouncilRound;
use swarm_core::gates::{
    DecisionCard, DecisionKind, DecisionStatus, GateInput, OverridePolicy, ProofKind, ProofRecord,
    evaluate_completion_gate,
};
use swarm_core::ids::{CommitSha, DecisionCardId, RunId, SpecId, TreeOid};
use swarm_core::ports::CheckStatus;
use swarm_core::spec::SpecRecord;
use swarm_core::ticket::{Ticket, TicketState};
use swarm_core::types::{ModelFamily, Rigour};

use crate::support::{R, TS, blob, member, pass_verdict, red_ok, sha, ticket, tid, tree};

const SPEC_PATH: &str = "tests/t1.rs";

struct Fixture {
    run_id: RunId,
    tickets: Vec<Ticket>,
    specs: Vec<SpecRecord>,
    proofs: Vec<ProofRecord>,
    council: CouncilRound,
    head: CommitSha,
    tree: TreeOid,
    spec_hashes: BTreeMap<String, String>,
    decisions: Vec<DecisionCard>,
}

impl Fixture {
    fn new() -> R<Self> {
        let (build, head, code_tree) = (sha('a')?, sha('b')?, tree('1')?);
        let mut t1 = ticket("t1", &["src/core.rs"], &[])?;
        t1.state = TicketState::Merged;
        t1.head_sha = Some(build.clone());
        t1.merged_sha = Some(head.clone());

        let mut spec = SpecRecord::new_draft(
            SpecId::parse("spec-1")?,
            tid("t1")?,
            1,
            member("spec-author-1")?,
            sha('0')?,
            &[SPEC_PATH.to_owned()],
            vec![],
        )?;
        spec.record_red_test(red_ok())?;
        spec.record_verdict(pass_verdict("spec-rev-1")?, &[])?;
        let spec_hashes = BTreeMap::from([(SPEC_PATH.to_owned(), blob(SPEC_PATH))]);
        spec.lock(&spec_hashes)?;

        let proofs = vec![
            proof(Some("t1"), ProofKind::DiffSignoff, &build, &code_tree, true)?,
            proof(None, ProofKind::FullCheck, &head, &code_tree, true)?,
            proof(None, ProofKind::SpecTests, &head, &code_tree, true)?,
            proof(
                None,
                ProofKind::ProjectCheck("formal".to_owned()),
                &head,
                &code_tree,
                true,
            )?,
        ];
        let judges = vec![
            (member("judge-1-1")?, ModelFamily::Claude),
            (member("judge-1-2")?, ModelFamily::OpenAi),
        ];
        let mut council = CouncilRound::new(
            "council-1".to_owned(),
            head.clone(),
            code_tree.clone(),
            0,
            1,
            judges.clone(),
            false,
        )?;
        for (name, family) in &judges {
            council.record_judge_submission(
                name,
                family,
                vec![],
                Some(swarm_core::council::ReviewCoverage::default()),
            )?;
        }
        Ok(Self {
            run_id: RunId::parse("run-1")?,
            tickets: vec![t1],
            specs: vec![spec],
            proofs,
            council,
            head,
            tree: code_tree,
            spec_hashes,
            decisions: vec![],
        })
    }

    fn input(&self, rigour: Rigour) -> GateInput<'_> {
        GateInput {
            run_id: &self.run_id,
            rigour,
            tickets: &self.tickets,
            specs: &self.specs,
            proofs: &self.proofs,
            council: Some(&self.council),
            decisions: &self.decisions,
            required_project_checks: &[],
            current_head_sha: Some(&self.head),
            current_code_tree_oid: Some(&self.tree),
            current_spec_file_hashes: &self.spec_hashes,
            spec_exceptions: &[],
            unreviewed_commits: 0,
            changed_file_count: 1,
            cli_override_reason: None,
        }
    }

    fn card(
        &self,
        id: &str,
        gate: &str,
        kind: DecisionKind,
        status: DecisionStatus,
    ) -> R<DecisionCard> {
        Ok(DecisionCard {
            id: DecisionCardId::parse(id)?,
            run_id: self.run_id.clone(),
            kind,
            gate_id: Some(gate.to_owned()),
            code_tree_oid: Some(self.tree.clone()),
            title: "waive".to_owned(),
            reruns: Vec::new(),
            body: "owner decision".to_owned(),
            options: vec![],
            status,
            resolution_choice: None,
            resolution_note: None,
        })
    }
}

fn proof(
    ticket_id: Option<&str>,
    kind: ProofKind,
    commit: &CommitSha,
    code_tree: &TreeOid,
    passed: bool,
) -> R<ProofRecord> {
    Ok(ProofRecord {
        ticket_id: ticket_id.map(tid).transpose()?,
        kind,
        commit_sha: commit.clone(),
        code_tree_oid: code_tree.clone(),
        actor: member("broker")?,
        passed,
        status: if passed {
            CheckStatus::Passed
        } else {
            CheckStatus::Failed
        },
        summary: "proof".to_owned(),
        output: None,
        duration_ms: 0,
        env_keys: Vec::new(),
        inherited_from_baseline: false,
        created_at_utc: TS.to_owned(),
    })
}

fn codes(input: &GateInput<'_>) -> Vec<String> {
    evaluate_completion_gate(input)
        .blockers
        .into_iter()
        .map(|b| b.code)
        .collect()
}

#[test]
fn gates_pass_with_current_proofs_and_list_every_missing_obligation() -> R {
    let f = Fixture::new()?;
    let batch_council_proofs = vec![proof(None, ProofKind::FullCheck, &f.head, &f.tree, true)?];
    assert!(
        evaluate_completion_gate(&GateInput {
            specs: &[],
            proofs: &batch_council_proofs,
            unreviewed_commits: 2,
            ..f.input(Rigour::Standard)
        })
        .passed,
        "Standard (Batch Council) needs FullCheck + BlindCouncil without specs or ticket signoffs"
    );
    assert!(evaluate_completion_gate(&f.input(Rigour::Formal)).passed);

    let bare = GateInput {
        specs: &[],
        proofs: &[],
        council: None,
        required_project_checks: &["bench".to_owned()],
        unreviewed_commits: 1,
        ..f.input(Rigour::Formal)
    };
    let result = evaluate_completion_gate(&bare);
    let found: Vec<&str> = result.blockers.iter().map(|b| b.code.as_str()).collect();
    for expected in [
        "full_check_on_head",
        "independent_ticket_signoff",
        "locked_spec_tests",
        "blind_council_passed",
        "project_check:bench",
        "project_check:formal",
        "no_unreviewed_commits",
    ] {
        assert!(found.contains(&expected), "missing blocker {expected}");
    }
    assert!(
        result
            .blockers
            .iter()
            .all(|b| b.override_policy == OverridePolicy::OwnerDecisionOnly)
    );
    Ok(())
}

#[test]
fn passed_council_on_current_tree_covers_council_fix_commits() -> R {
    let f = Fixture::new()?;
    let fixed = |rigour| GateInput {
        unreviewed_commits: 2,
        ..f.input(rigour)
    };
    assert!(evaluate_completion_gate(&fixed(Rigour::Standard)).passed);
    assert!(evaluate_completion_gate(&fixed(Rigour::Formal)).passed);
    assert_eq!(codes(&fixed(Rigour::Fast)), vec!["no_unreviewed_commits"]);
    let no_council = GateInput {
        council: None,
        ..fixed(Rigour::Formal)
    };
    assert!(codes(&no_council).contains(&"no_unreviewed_commits".to_owned()));
    Ok(())
}

#[test]
fn unmerged_tickets_are_never_waivable() -> R {
    let mut f = Fixture::new()?;
    f.tickets[0].state = TicketState::Building;
    f.decisions = vec![f.card(
        "dc-1",
        "all_tickets_merged",
        DecisionKind::GateOverride,
        DecisionStatus::Approved,
    )?];
    let result = evaluate_completion_gate(&GateInput {
        cli_override_reason: Some("ship it anyway"),
        ..f.input(Rigour::Fast)
    });
    assert!(!result.passed);
    assert_eq!(result.blockers.len(), 1);
    assert_eq!(result.blockers[0].code, "all_tickets_merged");
    assert_eq!(result.blockers[0].override_policy, OverridePolicy::None);
    assert_eq!(result.approved_overrides, Vec::new());
    Ok(())
}

#[test]
fn cli_waivers_need_a_reason_and_are_audited() -> R {
    let f = Fixture::new()?;
    let blank = GateInput {
        proofs: &[],
        cli_override_reason: Some("   "),
        ..f.input(Rigour::Fast)
    };
    assert!(!evaluate_completion_gate(&blank).passed);
    let waived = evaluate_completion_gate(&GateInput {
        cli_override_reason: Some("CI runs the suite out of band"),
        ..blank
    });
    assert!(waived.passed);
    assert_eq!(
        waived.cli_waived_gates,
        vec!["full_check_on_head", "independent_ticket_signoff"]
    );
    Ok(())
}

#[test]
fn override_cards_must_match_run_gate_status_kind_and_code_tree() -> R {
    let mut f = Fixture::new()?;
    let gate = "full_check_on_head";
    let mut cross_run = f.card(
        "dc-run",
        gate,
        DecisionKind::GateOverride,
        DecisionStatus::Approved,
    )?;
    cross_run.run_id = RunId::parse("run-other")?;
    let mut stale = f.card(
        "dc-stale",
        gate,
        DecisionKind::GateOverride,
        DecisionStatus::Approved,
    )?;
    stale.code_tree_oid = Some(tree('9')?);
    f.decisions = vec![
        f.card(
            "dc-pending",
            gate,
            DecisionKind::GateOverride,
            DecisionStatus::Pending,
        )?,
        f.card(
            "dc-rejected",
            gate,
            DecisionKind::GateOverride,
            DecisionStatus::Rejected,
        )?,
        f.card(
            "dc-wrong",
            "blind_council_passed",
            DecisionKind::GateOverride,
            DecisionStatus::Approved,
        )?,
        f.card(
            "dc-budget",
            gate,
            DecisionKind::BudgetPause,
            DecisionStatus::Approved,
        )?,
        cross_run,
        stale,
    ];
    let without_full = &f.proofs[..1];
    assert_eq!(
        codes(&GateInput {
            proofs: without_full,
            ..f.input(Rigour::Fast)
        }),
        vec![gate]
    );

    f.decisions.push(f.card(
        "dc-ok",
        gate,
        DecisionKind::GateOverride,
        DecisionStatus::Approved,
    )?);
    let ok = evaluate_completion_gate(&GateInput {
        proofs: without_full,
        ..f.input(Rigour::Fast)
    });
    assert!(ok.passed);
    assert_eq!(
        ok.approved_overrides,
        vec![(gate.to_owned(), DecisionCardId::parse("dc-ok")?)]
    );
    Ok(())
}

#[test]
fn council_escalation_card_waives_only_the_council_gate() -> R {
    let mut f = Fixture::new()?;
    f.decisions = vec![f.card(
        "dc-esc",
        "blind_council_passed",
        DecisionKind::CouncilEscalation,
        DecisionStatus::Approved,
    )?];
    let result = evaluate_completion_gate(&GateInput {
        council: None,
        ..f.input(Rigour::Standard)
    });
    assert!(result.passed, "{result:?}");
    assert_eq!(result.approved_overrides[0].0, "blind_council_passed");
    Ok(())
}

#[test]
fn escalation_cards_cannot_waive_other_gates_and_a_missing_tree_never_matches() -> R {
    let mut f = Fixture::new()?;
    let without_full: Vec<ProofRecord> = f
        .proofs
        .iter()
        .filter(|p| p.kind != ProofKind::FullCheck)
        .cloned()
        .collect();
    f.decisions = vec![f.card(
        "dc-esc",
        "full_check_on_head",
        DecisionKind::CouncilEscalation,
        DecisionStatus::Approved,
    )?];
    assert_eq!(
        codes(&GateInput {
            proofs: &without_full,
            ..f.input(Rigour::Fast)
        }),
        vec!["full_check_on_head"]
    );

    let mut untreed = f.card(
        "dc-none",
        "blind_council_passed",
        DecisionKind::GateOverride,
        DecisionStatus::Approved,
    )?;
    untreed.code_tree_oid = None;
    f.decisions = vec![untreed];
    let result = evaluate_completion_gate(&GateInput {
        council: None,
        current_code_tree_oid: None,
        ..f.input(Rigour::Standard)
    });
    assert!(!result.passed);
    assert_eq!(
        result.approved_overrides,
        Vec::<(String, DecisionCardId)>::new()
    );
    Ok(())
}

#[test]
fn tampered_or_missing_spec_files_block_completion() -> R {
    let f = Fixture::new()?;
    let tampered = BTreeMap::from([(SPEC_PATH.to_owned(), "e".repeat(40))]);
    let missing = BTreeMap::new();
    for hashes in [&tampered, &missing] {
        assert_eq!(
            codes(&GateInput {
                current_spec_file_hashes: hashes,
                ..f.input(Rigour::Formal)
            }),
            vec!["locked_spec_tests"]
        );
    }
    Ok(())
}

#[test]
fn a_failing_rerun_supersedes_an_earlier_pass() -> R {
    let mut f = Fixture::new()?;
    let (head, code_tree, build) = (f.head.clone(), f.tree.clone(), sha('a')?);
    f.proofs
        .push(proof(None, ProofKind::FullCheck, &head, &code_tree, false)?);
    f.proofs.push(proof(
        Some("t1"),
        ProofKind::DiffSignoff,
        &build,
        &code_tree,
        false,
    )?);
    f.proofs
        .push(proof(None, ProofKind::SpecTests, &head, &code_tree, false)?);
    assert_eq!(
        codes(&f.input(Rigour::Formal)),
        vec![
            "full_check_on_head",
            "independent_ticket_signoff",
            "locked_spec_tests"
        ]
    );
    f.proofs
        .push(proof(None, ProofKind::FullCheck, &head, &code_tree, true)?);
    assert!(!codes(&f.input(Rigour::Formal)).contains(&"full_check_on_head".to_owned()));
    Ok(())
}

#[test]
fn formal_and_bench_commits_keep_proofs_on_the_same_code_tree() -> R {
    let mut f = Fixture::new()?;
    let (code_tree, formal_head, bench_head) = (f.tree.clone(), sha('c')?, sha('d')?);
    f.proofs.push(proof(
        None,
        ProofKind::ProjectCheck("formal".to_owned()),
        &formal_head,
        &code_tree,
        true,
    )?);
    f.proofs.push(proof(
        None,
        ProofKind::ProjectCheck("bench".to_owned()),
        &bench_head,
        &code_tree,
        true,
    )?);
    f.head = bench_head;
    let checks = ["bench".to_owned()];
    let input = GateInput {
        required_project_checks: &checks,
        changed_file_count: 3,
        ..f.input(Rigour::Formal)
    };
    assert!(evaluate_completion_gate(&input).passed);

    let moved = tree('2')?;
    let moved_codes = codes(&GateInput {
        current_code_tree_oid: Some(&moved),
        ..input
    });
    assert!(moved_codes.contains(&"project_check:bench".to_owned()));
    assert!(moved_codes.contains(&"project_check:formal".to_owned()));
    Ok(())
}
