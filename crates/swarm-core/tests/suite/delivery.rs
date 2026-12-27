//! Finishing a run and being allowed to deliver it are separate facts: confirmed P0/P1
//! findings block delivery until an independent look at them settles each one.

use swarm_core::council::{AuditVerdict, CouncilStatus, FindingSeverity, RepairFailure};
use swarm_core::delivery::DeliveryState;
use swarm_core::scheduler::{RunSnapshot, RunState, SchedulerEvent};
use swarm_core::types::{MAX_COUNCIL_FIX_ROUNDS_LIMIT, ModelFamily, Rigour};

use crate::controls::approve_choice;
use crate::council_repairs::{fixing, land};
use crate::support::{
    R, adv, audit, finding, finish_ticket, judge, launch, opened_card, pass_final_checks, round_id,
    snapshot, ticket,
};

fn blockers(snap: &RunSnapshot) -> Vec<String> {
    let status = snap.delivery_status();
    status.blockers.into_iter().map(|b| b.file_path).collect()
}

/// Bounces with a new reason each time until the fix rounds are used up.
fn exhaust(snap: &mut RunSnapshot) -> R {
    for n in 0..MAX_COUNCIL_FIX_ROUNDS_LIMIT {
        let event = SchedulerEvent::CouncilFixBounced {
            round_id: round_id(snap)?,
            detail: format!("conflicts in part {n}"),
            head: None,
            check: None,
        };
        adv(snap, event)?;
    }
    Ok(())
}

#[test]
fn an_exhausted_p1_completes_the_run_but_blocks_delivery() -> R {
    let mut snap = fixing(FindingSeverity::P1, &["src/a.rs"])?;
    assert_eq!(snap.delivery_status().state, DeliveryState::Pending);
    assert_eq!(blockers(&snap), ["src/a.rs"]);
    exhaust(&mut snap)?;
    let status = snap.delivery_status();
    assert_eq!(status.execution, RunState::Completed);
    assert_eq!(status.state, DeliveryState::Blocked);
    let refusal = snap.delivery_refusal().ok_or("not refused")?;
    assert!(refusal.contains("[P1] src/a.rs: defect in"), "{refusal}");
    // Saved before the ledger existed: the round itself still blocks.
    snap.unresolved_defects.clear();
    assert_eq!(snap.delivery_status().state, DeliveryState::Blocked);
    Ok(())
}

#[test]
fn waiving_the_council_does_not_clear_a_confirmed_p0() -> R {
    let mut snap = fixing(FindingSeverity::P0, &["src/a.rs"])?;
    exhaust(&mut snap)?;
    let card = snap.pending_card().ok_or("no card")?.clone();
    assert!(
        card.body.contains("still cannot be applied"),
        "{}",
        card.body
    );
    approve_choice(&mut snap, &card.id, "Waive Blind Council")?;
    let status = snap.delivery_status();
    assert_eq!(status.execution, RunState::Completed);
    assert_eq!(status.state, DeliveryState::Blocked);
    Ok(())
}

#[test]
fn a_clean_review_of_the_repaired_code_unblocks_delivery() -> R {
    let mut snap = fixing(FindingSeverity::P1, &["src/a.rs"])?;
    land(&mut snap, '3', &[1])?;
    assert_eq!(
        blockers(&snap),
        ["src/a.rs"],
        "landing alone proves nothing"
    );
    judge(&mut snap, 0, vec![])?;
    judge(&mut snap, 1, vec![])?;
    assert_eq!(snap.state, RunState::Completed);
    assert_eq!(snap.delivery_status().state, DeliveryState::Ready);
    assert_eq!(snap.delivery_refusal(), None);
    Ok(())
}

#[test]
fn new_judges_on_unchanged_code_clear_a_defect_only_through_a_second_audit() -> R {
    let mut snap = fixing(FindingSeverity::P0, &["src/a.rs"])?;
    exhaust(&mut snap)?;
    let card = snap.pending_card().ok_or("no card")?.id.clone();
    approve_choice(&mut snap, &card, "Re-run Judges")?;
    judge(&mut snap, 0, vec![])?;
    judge(&mut snap, 1, vec![])?;
    let status = snap.council.as_ref().map(|c| c.status);
    assert_eq!(
        status,
        Some(CouncilStatus::Auditing),
        "silence is no verdict"
    );

    let mut upheld = snap.clone();
    let actions = audit(&mut upheld, 1, "auditor-2", AuditVerdict::Confirmed)?;
    opened_card(&actions)?;
    assert_eq!(blockers(&upheld), ["src/a.rs"]);
    assert_eq!(
        upheld.unresolved_defects.len(),
        1,
        "one defect, listed once"
    );
    assert_eq!(upheld.unresolved_defects[0].round_id, "council-1");

    let mut duplicate = snap.clone();
    audit(&mut duplicate, 1, "auditor-2", AuditVerdict::Duplicate)?;
    assert_eq!(duplicate.delivery_status().state, DeliveryState::Blocked);
    assert_eq!(blockers(&duplicate), ["src/a.rs"]);

    audit(&mut snap, 1, "auditor-2", AuditVerdict::FalsePositive)?;
    assert_eq!(snap.state, RunState::Completed);
    assert_eq!(snap.delivery_status().state, DeliveryState::Ready);
    Ok(())
}

#[test]
fn an_inherited_blocker_requires_review_of_its_file_in_the_replacement() -> R {
    use swarm_core::council::{CouncilScopeDisposition, ReviewCoverage};
    for (file, scoped, expected) in [
        ("src/a.rs", false, DeliveryState::Ready),
        ("src/b.rs", false, DeliveryState::Pending),
        ("src/a.rs", true, DeliveryState::Blocked),
    ] {
        let mut s = fixing(FindingSeverity::P1, &["src/a.rs"])?;
        land(&mut s, '3', &[1])?;
        s.unresolved_defects[0].origin_run_id = swarm_core::ids::RunId::parse("predecessor")?;
        let r = s.council.as_mut().ok_or("missing round")?;
        r.scope_disposition = Some(if scoped {
            CouncilScopeDisposition::Scoped
        } else {
            CouncilScopeDisposition::InitialFull
        });
        let round_id = r.id.clone();
        for (judge, judge_family) in r.expected_judges.clone() {
            let manifest = vec![file.to_owned()];
            let coverage = Some(ReviewCoverage::from_submission(
                manifest.clone(),
                vec![],
                &manifest,
            ));
            adv(
                &mut s,
                SchedulerEvent::CouncilJudgeSubmitted {
                    round_id: round_id.clone(),
                    judge,
                    judge_family,
                    findings: vec![],
                    coverage,
                },
            )?;
        }
        assert_eq!(
            s.delivery_status().state,
            expected,
            "{file} scoped={scoped}"
        );
    }
    Ok(())
}

#[test]
fn duplicate_or_out_of_scope_does_not_dismiss_an_existing_confirmed_finding() -> R {
    for verdict in [AuditVerdict::Duplicate, AuditVerdict::OutOfScope] {
        let mut s = fixing(FindingSeverity::P1, &["src/a.rs"])?;
        land(&mut s, '3', &[1])?;
        judge(&mut s, 0, vec![finding(FindingSeverity::P1, "src/a.rs")])?;
        judge(&mut s, 1, vec![])?;
        audit(&mut s, 1, "auditor-1", verdict)?;
        assert_eq!(s.delivery_status().state, DeliveryState::Blocked);
    }
    Ok(())
}

#[test]
fn a_matching_report_does_not_bypass_review_of_an_inherited_defect() -> R {
    for verdict in [AuditVerdict::FalsePositive, AuditVerdict::Duplicate] {
        let mut s = fixing(FindingSeverity::P1, &["src/a.rs"])?;
        land(&mut s, '3', &[1])?;
        s.unresolved_defects[0].origin_run_id = swarm_core::ids::RunId::parse("predecessor")?;
        judge(&mut s, 0, vec![finding(FindingSeverity::P1, "src/a.rs")])?;
        judge(&mut s, 1, vec![])?;
        audit(&mut s, 1, "auditor-1", verdict)?;
        assert_eq!(s.delivery_status().state, DeliveryState::Blocked);
    }
    Ok(())
}

#[test]
fn a_dropped_judges_confirmed_finding_keeps_blocking() -> R {
    let mut snap = fixing(FindingSeverity::P1, &["src/a.rs", "src/b.rs"])?;
    // Only one of the two was repaired; the reviewed tree still has the other.
    land(&mut snap, '3', &[1])?;
    judge(&mut snap, 0, vec![])?;
    judge(&mut snap, 1, vec![])?;
    audit(&mut snap, 2, "auditor-1", AuditVerdict::Confirmed)?;
    // Its finding leaves the round, as dropping or re-running a judge does.
    let round = snap.council.as_mut().ok_or("no council")?;
    round.findings.clear();
    round.status = CouncilStatus::Judging;
    round.submitted_judges.clear();
    judge(&mut snap, 0, vec![])?;
    judge(&mut snap, 1, vec![])?;
    assert_eq!(snap.state, RunState::Completed);
    assert_eq!(blockers(&snap), ["src/b.rs"]);
    assert_eq!(snap.delivery_status().state, DeliveryState::Blocked);
    Ok(())
}

#[test]
fn a_single_family_pass_never_clears_an_earlier_blocker() -> R {
    let mut snap = snapshot(Rigour::Standard, &[ModelFamily::Claude], &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut snap, "t1", "unused", '1')?;
    pass_final_checks(&mut snap)?;
    judge(&mut snap, 0, vec![finding(FindingSeverity::P1, "src/a.rs")])?;
    audit(&mut snap, 1, "auditor-1", AuditVerdict::Confirmed)?;
    land(&mut snap, '3', &[1])?;
    let card = opened_card(&judge(&mut snap, 0, vec![])?)?;
    approve_choice(&mut snap, &card, "Waive Blind Council")?;
    assert_eq!(snap.state, RunState::Completed);
    assert_eq!(snap.delivery_status().state, DeliveryState::Blocked);
    Ok(())
}

#[test]
fn raw_reports_an_audit_rejects_never_block() -> R {
    let mut snap = snapshot(Rigour::Standard, &crate::support::two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/a.rs"], &[])?])?;
    finish_ticket(&mut snap, "t1", "unused", '1')?;
    pass_final_checks(&mut snap)?;
    let raw = vec![
        finding(FindingSeverity::P1, "src/a.rs"),
        finding(FindingSeverity::P2, "src/b.rs"),
    ];
    judge(&mut snap, 0, raw)?;
    judge(&mut snap, 1, vec![])?;
    audit(&mut snap, 1, "auditor-1", AuditVerdict::FalsePositive)?;
    let counts = snap.council.as_ref().ok_or("no council")?.summary();
    assert_eq!((counts.raw_reports, counts.confirmed_blockers), (2, 0));
    assert_eq!(snap.delivery_status().state, DeliveryState::Ready);
    assert!(
        !snap
            .repair_attempts
            .iter()
            .any(|a| a.failure == RepairFailure::Defect)
    );
    Ok(())
}

#[test]
fn an_inherited_path_absent_from_the_entire_diff_gets_a_real_audit() -> R {
    use crate::support::{judge_reviewed, member};
    use swarm_core::council::CouncilScopeDisposition;
    use swarm_core::scheduler::SchedulerAction;
    let mut s = fixing(FindingSeverity::P1, &["src/a.rs"])?;
    land(&mut s, '3', &[1])?;
    s.unresolved_defects[0].origin_run_id = swarm_core::ids::RunId::parse("predecessor")?;
    s.council.as_mut().ok_or("round")?.scope_disposition =
        Some(CouncilScopeDisposition::InitialFull);
    judge_reviewed(&mut s, 0, vec![], &["src/b.rs"])?;
    let actions = judge_reviewed(&mut s, 1, vec![], &["src/b.rs"])?;
    assert!(
        matches!(actions.as_slice(),[SchedulerAction::StartTraceAudit {finding_ids,..}] if finding_ids==&[1])
    );
    let mut s: RunSnapshot = serde_json::from_value(serde_json::to_value(s)?)?;
    let round = s.council.as_ref().ok_or("round")?;
    assert_eq!(round.status, CouncilStatus::Auditing);
    assert_eq!(round.findings[0].file_path, "src/a.rs");
    assert_eq!(round.submitted_judges.len(), 2);
    assert!(
        round
            .judge_coverage
            .values()
            .all(|c| c.reviewed_files == ["src/b.rs"])
    );
    let round_id = round.id.clone();
    let ruling =
        |auditor: &str, verdict: AuditVerdict, note: Option<String>| -> R<SchedulerEvent> {
            Ok(SchedulerEvent::CouncilAuditSubmitted {
                round_id: round_id.clone(),
                finding_id: 1,
                auditor: member(auditor)?,
                verdict,
                note,
            })
        };
    let fp = AuditVerdict::FalsePositive;
    assert!(
        adv(
            &mut s,
            ruling("judge-2-1", fp, Some("my own claim".into()))?
        )
        .is_err()
    );
    assert!(adv(&mut s, ruling("auditor", fp, None)?).is_err());
    for verdict in [
        AuditVerdict::OutOfScope,
        AuditVerdict::Duplicate,
        AuditVerdict::Confirmed,
    ] {
        let mut copy = s.clone();
        adv(
            &mut copy,
            ruling("auditor", verdict, Some("not dismissed".into()))?,
        )?;
        assert_eq!(blockers(&copy), ["src/a.rs"]);
    }
    adv(
        &mut s,
        ruling(
            "auditor",
            fp,
            Some("The replacement uses the original file with no unsupported write.".into()),
        )?,
    )?;
    assert_eq!(s.delivery_status().state, DeliveryState::Ready);
    assert_eq!(blockers(&s), Vec::<String>::new());
    Ok(())
}

#[test]
fn a_judge_cannot_submit_location_text_or_escaping_paths_as_files() -> R {
    let mut s = fixing(FindingSeverity::P1, &["src/a.rs"])?;
    land(&mut s, '3', &[1])?;
    for invalid in [
        "",
        "src/a.rs:12",
        "src/a.rs:12:3",
        "src/a.rs#L7",
        "./src/a.rs",
        "../outside",
        "/absolute",
        "src/**",
    ] {
        let prior = s.council.clone();
        assert!(
            judge(&mut s, 0, vec![finding(FindingSeverity::P1, invalid)]).is_err(),
            "{invalid}"
        );
        assert_eq!(s.council, prior);
    }
    judge(&mut s, 0, vec![finding(FindingSeverity::P1, "src/a.rs")])?;
    Ok(())
}

#[test]
fn only_matching_full_manifests_can_place_an_inherited_finding_into_audit() -> R {
    use crate::support::judge_reviewed;
    use swarm_core::council::CouncilScopeDisposition;
    for scope in [
        None,
        Some(CouncilScopeDisposition::Scoped),
        Some(CouncilScopeDisposition::InitialFull),
    ] {
        let mut s = fixing(FindingSeverity::P0, &["src/a.rs"])?;
        land(&mut s, '3', &[1])?;
        s.unresolved_defects[0].origin_run_id = swarm_core::ids::RunId::parse("predecessor")?;
        s.council.as_mut().ok_or("round")?.scope_disposition = scope;
        judge_reviewed(&mut s, 0, vec![], &["src/b.rs"])?;
        let other = if scope == Some(CouncilScopeDisposition::InitialFull) {
            "src/c.rs"
        } else {
            "src/b.rs"
        };
        judge_reviewed(&mut s, 1, vec![], &[other])?;
        assert_eq!(blockers(&s), ["src/a.rs"]);
        assert_eq!(s.delivery_status().state, DeliveryState::Blocked);
    }
    Ok(())
}

#[test]
fn bracketed_judge_paths_need_exact_manifest_membership() -> R {
    use crate::support::judge_reviewed;
    for path in [
        "app/[id].tsx",
        "app/[...slug]/index.ts",
        "app/[[...slug]].tsx",
    ] {
        let mut s = fixing(FindingSeverity::P1, &["src/a.rs"])?;
        land(&mut s, '3', &[1])?;
        let report = || vec![finding(FindingSeverity::P1, path)];
        let prior = s.council.clone();
        assert!(judge(&mut s, 0, report()).is_err());
        assert!(judge_reviewed(&mut s, 0, report(), &["app/i.tsx", "app/d.tsx"]).is_err());
        for pattern in [
            "app/[a-z].tsx",
            "app/*.tsx",
            "app/?.tsx",
            "app/[id].tsx:12",
            "app/[id].tsx#L9",
        ] {
            assert!(
                judge_reviewed(
                    &mut s,
                    0,
                    vec![finding(FindingSeverity::P1, pattern)],
                    &[path]
                )
                .is_err()
            );
        }
        assert_eq!(s.council, prior);
        judge_reviewed(&mut s, 0, report(), &[path])?;
        let round = s.council.as_ref().ok_or("round")?;
        assert_eq!(round.findings[0].file_path, path);
        assert_eq!(round.findings[0].severity, FindingSeverity::P1);
    }
    Ok(())
}
