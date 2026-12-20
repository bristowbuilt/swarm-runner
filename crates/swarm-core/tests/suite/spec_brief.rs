//! Tests for `RunSpecBrief` validation, plan-vs-brief gating, enriched `Ticket`
//! prompt rendering, and `SpecBriefSubmitted` / `PlanReviewEscalated` scheduler flows.

use swarm_core::config::PlanningConfig;
use swarm_core::controls::{Actor, DecisionChoice};
use swarm_core::error::CoreError;
use swarm_core::gates::{DecisionKind, DecisionStatus};
use swarm_core::scheduler::{PauseReason, RunState, SchedulerAction, SchedulerEvent};
use swarm_core::spec_brief::{
    MAX_SPEC_BRIEF_BYTES, RunSpecBrief, SpecInvariant, SpecPattern, SpecRequirement,
    spec_brief_json_len, validate_plan_against_brief, validate_spec_brief,
};
use swarm_core::ticket::{MAX_DEP_SUMMARY_CHARS, Ticket, TicketDag, compose_ticket_prompt};
use swarm_core::types::Rigour;

use crate::support::{R, adv, opened_card, snapshot, three_families, ticket};

fn valid_brief() -> RunSpecBrief {
    RunSpecBrief {
        requirements: vec![
            SpecRequirement {
                id: "R1".to_owned(),
                summary: "Persist spec brief losslessly".to_owned(),
                source: "goal:1".to_owned(),
            },
            SpecRequirement {
                id: "R2".to_owned(),
                summary: "Escalate unresolved plan reviews to owner".to_owned(),
                source: "goal:2".to_owned(),
            },
        ],
        invariants: vec![SpecInvariant {
            id: "INV1".to_owned(),
            rule: "swarm-core remains pure".to_owned(),
            source: "rules/repo.md".to_owned(),
        }],
        existing_patterns: vec![SpecPattern {
            existing_path: "./crates\\swarm-core/src/ticket.rs".to_owned(),
            pattern: "Use BTreeMap/BTreeSet for deterministic checks".to_owned(),
        }],
        non_goals: vec!["No UI changes in core ticket".to_owned()],
    }
}

fn rich_ticket(id: &str, owned: &[&str], deps: &[&str], reqs: &[&str]) -> R<Ticket> {
    let mut t = ticket(id, owned, deps)?;
    t.covers_requirements = reqs.iter().map(|s| (*s).to_owned()).collect();
    t.acceptance_scenarios = vec![
        format!("happy path for {id}"),
        format!("failure path for {id}"),
        format!("reload lifecycle for {id}"),
    ];
    t.must_haves = vec![
        format!("keep {id} pure"),
        format!("cover error path in {id}"),
    ];
    t.reference_files = vec!["crates/swarm-core/src/lib.rs".to_owned()];
    t.wiring = vec![format!("wire {id} into scheduler")];
    t.handoff_summary = Some(format!("{id} completed cleanly"));
    Ok(t)
}

#[test]
fn validate_spec_brief_accepts_valid_and_matches_serde_json_len() -> R {
    let brief = valid_brief();
    validate_spec_brief(&brief)?;
    let encoded = serde_json::to_vec(&brief)?;
    assert_eq!(spec_brief_json_len(&brief), encoded.len());

    // Quotes, backslashes, control chars, and multibyte UTF-8 all match serde_json byte-for-byte.
    let escaped = RunSpecBrief {
        requirements: vec![SpecRequirement {
            id: "R\"1".to_owned(),
            summary: "line1\nline2\t\\path\x08\x0c\x1f🚀é".to_owned(),
            source: "doc\r\n§1".to_owned(),
        }],
        invariants: vec![SpecInvariant {
            id: "INV-1".to_owned(),
            rule: "a\x00b".to_owned(),
            source: "rules".to_owned(),
        }],
        existing_patterns: vec![SpecPattern {
            existing_path: "src/lib.rs".to_owned(),
            pattern: "quote \"here\"".to_owned(),
        }],
        non_goals: vec!["none\n".to_owned()],
    };
    validate_spec_brief(&escaped)?;
    assert_eq!(
        spec_brief_json_len(&escaped),
        serde_json::to_vec(&escaped)?.len()
    );
    Ok(())
}

#[test]
fn validate_spec_brief_rejects_every_invalid_shape_and_oversized_payload() -> R {
    // Empty requirements.
    let mut b = valid_brief();
    b.requirements.clear();
    assert!(validate_spec_brief(&b).is_err());

    // Empty / duplicate requirement IDs (including trimmed collision).
    let mut b = valid_brief();
    b.requirements[0].id = "   ".to_owned();
    assert!(validate_spec_brief(&b).is_err());
    let mut b = valid_brief();
    b.requirements[1].id = " R1 ".to_owned();
    assert!(validate_spec_brief(&b).is_err());

    // Blank requirement summary / source.
    let mut b = valid_brief();
    b.requirements[0].summary = " \t ".to_owned();
    assert!(validate_spec_brief(&b).is_err());
    let mut b = valid_brief();
    b.requirements[0].source = String::new();
    assert!(validate_spec_brief(&b).is_err());

    // Empty / duplicate invariant IDs and blank rule / source.
    let mut b = valid_brief();
    b.invariants[0].id = " ".to_owned();
    assert!(validate_spec_brief(&b).is_err());
    let mut b = valid_brief();
    let dup = b.invariants[0].clone();
    b.invariants.push(dup);
    assert!(validate_spec_brief(&b).is_err());
    let mut b = valid_brief();
    b.invariants[0].rule = "   ".to_owned();
    assert!(validate_spec_brief(&b).is_err());
    let mut b = valid_brief();
    b.invariants[0].source = String::new();
    assert!(validate_spec_brief(&b).is_err());

    // Blank pattern and unsafe existing_path values (POSIX, Windows, traversal, dot, NUL).
    let mut b = valid_brief();
    b.existing_patterns[0].pattern = "  ".to_owned();
    assert!(validate_spec_brief(&b).is_err());
    for bad_path in [
        "/etc/passwd",
        "C:\\Windows\\system32",
        "../outside.rs",
        "src/../escape.rs",
        ".",
        "   ",
        "src/bad\0.rs",
    ] {
        let mut b = valid_brief();
        b.existing_patterns[0].existing_path = bad_path.to_owned();
        let err = validate_spec_brief(&b).err().ok_or("expected path error")?;
        assert!(
            matches!(err, CoreError::OwnedPathViolation { .. }),
            "{bad_path:?} -> {err:?}"
        );
    }

    // Exact 16_384-byte boundary passes; 16_385 bytes fails.
    let mut boundary = valid_brief();
    boundary.existing_patterns.clear();
    boundary.invariants.clear();
    boundary.non_goals.clear();
    boundary.requirements.truncate(1);
    boundary.requirements[0].summary = String::new();
    let base_len = serde_json::to_vec(&boundary)?.len();
    boundary.requirements[0].summary = "a".repeat(MAX_SPEC_BRIEF_BYTES - base_len);
    assert_eq!(serde_json::to_vec(&boundary)?.len(), MAX_SPEC_BRIEF_BYTES);
    validate_spec_brief(&boundary)?;

    boundary.requirements[0].summary.push('a');
    assert_eq!(
        serde_json::to_vec(&boundary)?.len(),
        MAX_SPEC_BRIEF_BYTES + 1
    );
    assert!(validate_spec_brief(&boundary).is_err());
    Ok(())
}

#[test]
fn validate_plan_against_brief_enforces_coverage_minimums_and_path_fences() -> R {
    let brief = valid_brief();
    let planning = PlanningConfig {
        integration_paths: vec!["src/app.rs".to_owned(), "src/manifest.toml".to_owned()],
        frozen_paths: vec!["src/frozen/**".to_owned()],
        notes: None,
    };
    let protected = vec!["scripts/check.sh".to_owned()];

    // Happy path: parallel slices + final leaf seam owning integration_paths.
    let s1 = rich_ticket("s1", &["src/s1.rs"], &[], &["R1"])?;
    let s2 = rich_ticket("s2", &["src/s2.rs"], &[], &["R2"])?;
    let seam = rich_ticket(
        "seam",
        &["src/app.rs", "src/manifest.toml"],
        &["s1", "s2"],
        &[],
    )?;
    let check = |ts: &[Ticket]| validate_plan_against_brief(&brief, ts, &planning, &protected);
    check(&[s1.clone(), s2.clone(), seam.clone()])?;

    // Dropped requirement R2.
    let mut s2_dropped = s2.clone();
    s2_dropped.covers_requirements.clear();
    assert!(check(&[s1.clone(), s2_dropped, seam.clone()]).is_err());

    // Unknown requirement ID.
    let mut s2_unknown = s2.clone();
    s2_unknown.covers_requirements.push("R999".to_owned());
    assert!(check(&[s1.clone(), s2_unknown, seam.clone()]).is_err());

    // Fewer than 3 acceptance_scenarios.
    let mut few_scenarios = s1.clone();
    few_scenarios.acceptance_scenarios.truncate(2);
    assert!(check(&[few_scenarios, s2.clone(), seam.clone()]).is_err());

    // Fewer than 2 must_haves.
    let mut few_must_haves = s1.clone();
    few_must_haves.must_haves.truncate(1);
    assert!(check(&[few_must_haves, s2.clone(), seam.clone()]).is_err());

    // integration_paths on a non-leaf ticket.
    let mut non_leaf = s1.clone();
    non_leaf.owned_paths.push("src/app.rs".to_owned());
    let mut seam_no_app = seam.clone();
    seam_no_app.owned_paths = vec!["src/manifest.toml".to_owned()];
    assert!(check(&[non_leaf, s2.clone(), seam_no_app]).is_err());

    // integration_paths split across parallel slices.
    let mut p1 = s1.clone();
    p1.owned_paths.push("src/app.rs".to_owned());
    let mut p2 = s2.clone();
    p2.owned_paths.push("src/manifest.toml".to_owned());
    assert!(check(&[p1, p2]).is_err());

    // Overlap with [planning].frozen_paths.
    let mut frozen_hit = s1.clone();
    frozen_hit.owned_paths.push("src/frozen/keep.rs".to_owned());
    assert!(matches!(
        check(&[frozen_hit, s2.clone(), seam.clone()]),
        Err(CoreError::OwnedPathViolation { .. })
    ));

    // Overlap with protected check path (case-insensitive).
    let mut protected_hit = s1.clone();
    protected_hit
        .owned_paths
        .push("Scripts/Check.sh".to_owned());
    assert!(matches!(
        check(&[protected_hit, s2, seam]),
        Err(CoreError::OwnedPathViolation { .. })
    ));
    Ok(())
}

#[test]
fn ticket_serde_defaults_and_prompt_sections_truncate_dep_details() -> R {
    // Legacy JSON without the 5 new fields still decodes cleanly.
    let legacy = serde_json::json!({
        "id": "legacy",
        "title": "Legacy",
        "goal": "Old format",
        "state": "waiting_deps",
        "owned_paths": ["src/old.rs"],
        "depends_on": [],
        "base_sha": null,
        "head_sha": null,
        "merged_sha": null,
        "revision_count": 0
    });
    let decoded: Ticket = serde_json::from_value(legacy)?;
    assert_eq!(decoded.covers_requirements, Vec::<String>::new());
    assert_eq!(decoded.must_haves, Vec::<String>::new());
    assert_eq!(decoded.reference_files, Vec::<String>::new());
    assert_eq!(decoded.wiring, Vec::<String>::new());
    assert_eq!(decoded.handoff_summary, None);

    let mut dep = rich_ticket("dep", &["src/dep.rs"], &[], &["R1"])?;
    dep.handoff_summary = Some("h".repeat(700));
    dep.wiring = vec!["w".repeat(650)];

    let mut leaf = rich_ticket("leaf", &["src/leaf.rs"], &["dep"], &["R2"])?;
    leaf.must_haves = vec!["Never touch frozen files".to_owned()];
    leaf.reference_files = vec!["crates/swarm-core/src/spec_brief.rs".to_owned()];
    leaf.wiring = vec!["Register leaf handler in scheduler.rs".to_owned()];

    let dag = TicketDag::new(vec![dep, leaf])?;
    let prompt = compose_ticket_prompt(&dag.tickets()[1], dag.tickets());
    assert!(prompt.contains("## Must-Haves & Prohibitions"));
    assert!(prompt.contains("- Never touch frozen files"));
    assert!(prompt.contains("## Reference Files (Read First)"));
    assert!(prompt.contains("- `crates/swarm-core/src/spec_brief.rs`"));
    assert!(prompt.contains("## Wiring Contracts"));
    assert!(prompt.contains("- Register leaf handler in scheduler.rs"));
    assert!(prompt.contains("## Direct Dependencies"));

    let handoff_line = prompt
        .lines()
        .find_map(|l| l.trim().strip_prefix("- Handoff: "))
        .ok_or("missing Handoff line")?;
    assert!(handoff_line.chars().count() <= MAX_DEP_SUMMARY_CHARS);
    assert!(handoff_line.ends_with("..."));

    let wiring_line = prompt
        .lines()
        .find_map(|l| l.trim().strip_prefix("- Wiring: "))
        .ok_or("missing Wiring line")?;
    assert!(wiring_line.chars().count() <= MAX_DEP_SUMMARY_CHARS);
    assert!(wiring_line.ends_with("..."));
    Ok(())
}

fn resolve_card(
    snap: &mut swarm_core::scheduler::RunSnapshot,
    card_id: swarm_core::ids::DecisionCardId,
    status: DecisionStatus,
    choice: &str,
    note: Option<&str>,
    actor: Actor,
) -> Result<Vec<SchedulerAction>, CoreError> {
    adv(
        snap,
        SchedulerEvent::DecisionResolved {
            card_id,
            status,
            choice: Some(choice.to_owned()),
            note: note.map(str::to_owned),
            new_max_cost_usd: None,
            new_max_turns_per_worker: None,
            reassignment: None,
            drop_judge: None,
            actor,
        },
    )
}

#[test]
fn scheduler_validates_spec_brief_and_opens_plan_review_card() -> R {
    let mut snap = snapshot(Rigour::Standard, &three_families(), &[])?;
    let mut bad_brief = valid_brief();
    bad_brief.requirements.clear();
    assert!(
        adv(
            &mut snap,
            SchedulerEvent::SpecBriefSubmitted { brief: bad_brief }
        )
        .is_err()
    );
    assert_eq!(snap.spec_brief, None);

    adv(
        &mut snap,
        SchedulerEvent::SpecBriefSubmitted {
            brief: valid_brief(),
        },
    )?;
    let stored = snap.spec_brief.as_ref().ok_or("spec_brief not stored")?;
    assert_eq!(
        stored.existing_patterns[0].existing_path,
        "crates/swarm-core/src/ticket.rs"
    );

    let draft = vec![rich_ticket("t1", &["src/a.rs"], &[], &["R1", "R2"])?];
    let actions = adv(
        &mut snap,
        SchedulerEvent::PlanReviewEscalated {
            draft,
            feedback: "Need clearer seam split".to_owned(),
        },
    )?;
    let card_id = opened_card(&actions)?;
    assert_eq!(snap.state, RunState::Paused);
    assert_eq!(snap.pause_reason, Some(PauseReason::PlanReviewPending));
    assert!(actions.contains(&SchedulerAction::PauseRun {
        reason: PauseReason::PlanReviewPending,
    }));
    let card = snap.decisions.last().ok_or("missing card")?;
    assert_eq!(card.kind, DecisionKind::PlanReview);
    assert_eq!(
        card.options,
        vec![
            DecisionChoice::OPTION_APPROVE_PROCEED.to_owned(),
            DecisionChoice::OPTION_REVISE_PLAN.to_owned(),
            DecisionChoice::OPTION_CANCEL.to_owned(),
        ]
    );
    assert!(
        resolve_card(
            &mut snap,
            card_id,
            DecisionStatus::Approved,
            DecisionChoice::OPTION_APPROVE_PROCEED,
            None,
            Actor::Agent
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn plan_review_card_supports_revise_approve_and_cancel() -> R {
    let mut snap = snapshot(Rigour::Standard, &three_families(), &[])?;
    let draft = vec![rich_ticket("t1", &["src/a.rs"], &[], &["R1", "R2"])?];
    let esc1 = adv(
        &mut snap,
        SchedulerEvent::PlanReviewEscalated {
            draft: draft.clone(),
            feedback: "Need clearer seam split".to_owned(),
        },
    )?;
    let card1 = opened_card(&esc1)?;
    let revise_actions = resolve_card(
        &mut snap,
        card1,
        DecisionStatus::Approved,
        DecisionChoice::OPTION_REVISE_PLAN,
        Some("Put manifest in seam"),
        Actor::Owner,
    )?;
    assert_eq!(snap.state, RunState::Planning);
    assert_eq!(snap.pause_reason, None);
    let wake = revise_actions
        .iter()
        .find_map(|a| match a {
            SchedulerAction::WakeCoordinatorKickoff { draft, feedback } => {
                Some((draft, feedback.as_deref()))
            }
            _ => None,
        })
        .ok_or("expected WakeCoordinatorKickoff")?;
    assert_eq!(wake.0.len(), 1);
    assert!(
        wake.1
            .is_some_and(|f| f.contains("Need clearer seam split"))
    );
    assert!(wake.1.is_some_and(|f| f.contains("Put manifest in seam")));

    let esc2 = adv(
        &mut snap,
        SchedulerEvent::PlanReviewEscalated {
            draft: draft.clone(),
            feedback: "Second pass".to_owned(),
        },
    )?;
    let card2 = opened_card(&esc2)?;
    let approve_actions = resolve_card(
        &mut snap,
        card2,
        DecisionStatus::Approved,
        DecisionChoice::OPTION_APPROVE_PROCEED,
        None,
        Actor::Owner,
    )?;
    assert_eq!(snap.state, RunState::Running);
    assert_eq!(snap.tickets.len(), 1);
    assert!(approve_actions.iter().any(|a| matches!(
        a,
        SchedulerAction::DispatchBuilder { ticket_id } if ticket_id.as_str() == "t1"
    )));

    let mut cancel_snap = snapshot(Rigour::Standard, &three_families(), &[])?;
    let esc3 = adv(
        &mut cancel_snap,
        SchedulerEvent::PlanReviewEscalated {
            draft,
            feedback: "Abort".to_owned(),
        },
    )?;
    let card3 = opened_card(&esc3)?;
    let cancel_actions = resolve_card(
        &mut cancel_snap,
        card3,
        DecisionStatus::Rejected,
        DecisionChoice::OPTION_CANCEL,
        Some("scope changed"),
        Actor::Owner,
    )?;
    assert_eq!(cancel_snap.state, RunState::Cancelled);
    assert!(cancel_actions.contains(&SchedulerAction::CancelRun));
    Ok(())
}
