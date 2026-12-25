//! Unit tests for lens/role/member reassignment conflict rules and effective model reporting.

use swarm_core::config::{EffectiveConfig, RoleModelOverride};
use swarm_core::controls::{Actor, ModelReassignment, ModelTarget};
use swarm_core::ids::{CommitSha, MemberName, RepoId, RunId, TreeOid};
use swarm_core::ports::DriverKind;
use swarm_core::scheduler::RunSnapshot;
use swarm_core::types::{
    BudgetConfig, MemberRecord, MemberState, ModelFamily, Rigour, RoleId, VerifierLens,
    classify_model_family,
};

use super::{
    ALL_VERIFIER_LENSES, effective_lens_models, effective_member_models, find_family_rule_conflict,
    validate_reassignment,
};
use crate::error::EngineError;
use crate::model_router::ModelChoice;

type R = Result<(), Box<dyn std::error::Error>>;

fn choice(driver: DriverKind, provider: &str, model: &str) -> ModelChoice {
    ModelChoice {
        driver,
        provider: provider.to_owned(),
        model: model.to_owned(),
        command: None,
        family: classify_model_family(provider, model),
    }
}

fn ov(driver: DriverKind, provider: &str, model: &str) -> RoleModelOverride {
    RoleModelOverride {
        driver,
        provider: provider.to_owned(),
        model: model.to_owned(),
        command: None,
    }
}

fn pin(target: ModelTarget, c: &ModelChoice) -> ModelReassignment {
    ModelReassignment {
        target,
        driver: c.driver,
        provider: c.provider.clone(),
        model: c.model.clone(),
        family: c.family.clone(),
        family_rule_override: None,
        actor: Actor::Owner,
        reason: None,
        created_at_utc: "2026-01-01T00:00:00Z".to_owned(),
    }
}

fn snap(
    rigour: Rigour,
    families: Vec<ModelFamily>,
) -> Result<RunSnapshot, Box<dyn std::error::Error>> {
    Ok(RunSnapshot::new(
        RepoId::parse("repo")?,
        RunId::parse("run-1")?,
        rigour,
        CommitSha::parse(&"a".repeat(40))?,
        TreeOid::parse(&"b".repeat(40))?,
        families,
        Vec::new(),
        BudgetConfig::default(),
    )?)
}

fn member_row(
    name: &str,
    role: RoleId,
    lens: Option<VerifierLens>,
    provider: &str,
    model: &str,
) -> Result<MemberRecord, Box<dyn std::error::Error>> {
    Ok(MemberRecord {
        name: MemberName::parse(name)?,
        role,
        lens,
        blinded: lens == Some(VerifierLens::BlindJudge),
        ticket_id: None,
        provider: provider.to_owned(),
        model: model.to_owned(),
        worktree_path: None,
        state: MemberState::Waiting,
        session_id: None,
        turns_used: 0,
        current_turn_started_at: None,
        last_activity_at: None,
    })
}

fn multi_cfg() -> EffectiveConfig {
    let mut cfg = EffectiveConfig {
        default_model: Some(ov(DriverKind::ClaudeCli, "anthropic", "claude-default")),
        ..EffectiveConfig::default()
    };
    cfg.role_models.insert(
        RoleId::Verifier,
        ov(DriverKind::Acp, "antigravity", "gemini-verifier"),
    );
    cfg
}

fn three_fams() -> Vec<ModelFamily> {
    vec![
        ModelFamily::Claude,
        ModelFamily::Gemini,
        ModelFamily::OpenAi,
    ]
}

const DRIVERS: [DriverKind; 3] = [DriverKind::ClaudeCli, DriverKind::Acp, DriverKind::CodexCli];

#[test]
fn lens_conflicts_respect_rigour_and_allow_trace_audit() -> R {
    let cfg = multi_cfg();
    let claude = choice(DriverKind::ClaudeCli, "anthropic", "sonnet");
    let gemini = choice(DriverKind::Acp, "antigravity", "gemini-4-neon-medium");
    let conflict =
        |rigour, lens, c: &ModelChoice| -> Result<Option<String>, Box<dyn std::error::Error>> {
            let s = snap(rigour, three_fams())?;
            Ok(find_family_rule_conflict(
                &cfg,
                &DRIVERS,
                &s,
                &[],
                &ModelTarget::Lens(lens),
                c,
            ))
        };

    for (rigour, plan, spec, diff) in [
        (Rigour::Tweak, false, false, false),
        (Rigour::Fast, false, false, true),
        (Rigour::Standard, true, false, true),
        (Rigour::Formal, true, true, true),
    ] {
        assert_eq!(
            conflict(rigour, VerifierLens::PlanReview, &claude)?.is_some(),
            plan
        );
        assert_eq!(
            conflict(rigour, VerifierLens::SpecReview, &claude)?.is_some(),
            spec
        );
        assert_eq!(
            conflict(rigour, VerifierLens::DiffReview, &claude)?.is_some(),
            diff
        );
        assert!(conflict(rigour, VerifierLens::DiffReview, &gemini)?.is_none());
        assert!(conflict(rigour, VerifierLens::TraceAudit, &claude)?.is_none());
        assert!(conflict(rigour, VerifierLens::TraceAudit, &gemini)?.is_none());
    }
    Ok(())
}

#[test]
fn blind_judge_lens_and_member_pin_conflicts() -> R {
    let cfg = multi_cfg();
    let claude = choice(DriverKind::ClaudeCli, "anthropic", "sonnet");
    let openai = choice(DriverKind::CodexCli, "openai", "gpt-5.4");
    let s = snap(
        Rigour::Standard,
        vec![ModelFamily::Claude, ModelFamily::Gemini],
    )?;
    let judge = ModelTarget::Lens(VerifierLens::BlindJudge);

    let err = validate_reassignment(&cfg, &DRIVERS, &s, &[], &judge, &claude, false).err();
    assert!(matches!(err, Some(EngineError::Conflict(ref m)) if m.contains("council judge")));
    assert!(validate_reassignment(&cfg, &DRIVERS, &s, &[], &judge, &claude, true)?.is_some());

    let mut formal = snap(Rigour::Formal, three_fams())?;
    for name in ["coordinator", "spec-t1", "build-t1"] {
        formal
            .model_reassignments
            .push(pin(ModelTarget::Member(MemberName::parse(name)?), &openai));
    }
    for lens in [
        VerifierLens::PlanReview,
        VerifierLens::SpecReview,
        VerifierLens::DiffReview,
    ] {
        let got = find_family_rule_conflict(
            &cfg,
            &DRIVERS,
            &formal,
            &[],
            &ModelTarget::Lens(lens),
            &openai,
        );
        assert!(got.is_some(), "expected conflict for {lens}");
    }
    Ok(())
}

#[test]
fn author_roles_and_members_check_lens_pins_before_role_verifier() -> R {
    let cfg = multi_cfg();
    let claude = choice(DriverKind::ClaudeCli, "anthropic", "sonnet");
    let gemini = choice(DriverKind::Acp, "antigravity", "gemini-4-neon-medium");
    let openai = choice(DriverKind::CodexCli, "openai", "gpt-5.4");

    let mut s = snap(Rigour::Formal, three_fams())?;
    s.model_reassignments
        .push(pin(ModelTarget::Role(RoleId::Verifier), &gemini));
    s.model_reassignments
        .push(pin(ModelTarget::Lens(VerifierLens::DiffReview), &openai));

    for (target, expected_label) in [
        (ModelTarget::Role(RoleId::Builder), "lens 'diff_review'"),
        (
            ModelTarget::Member(MemberName::parse("build-t1")?),
            "diff reviewer 'review-t1'",
        ),
    ] {
        assert!(find_family_rule_conflict(&cfg, &DRIVERS, &s, &[], &target, &gemini).is_none());
        let msg = find_family_rule_conflict(&cfg, &DRIVERS, &s, &[], &target, &openai);
        assert!(
            msg.as_deref().is_some_and(|m| m.contains(expected_label)),
            "{msg:?}"
        );
    }

    // Standard rigour enforces build-t1 vs DiffReview and review-t1 vs Builder.
    let mut std_s = snap(Rigour::Standard, three_fams())?;
    std_s
        .model_reassignments
        .push(pin(ModelTarget::Lens(VerifierLens::DiffReview), &openai));
    let b1 = ModelTarget::Member(MemberName::parse("build-t1")?);
    let r1 = ModelTarget::Member(MemberName::parse("review-t1")?);
    let b_msg = find_family_rule_conflict(&cfg, &DRIVERS, &std_s, &[], &b1, &openai);
    assert!(
        b_msg
            .as_deref()
            .is_some_and(|m| m.contains("diff reviewer 'review-t1'")),
        "{b_msg:?}"
    );
    assert!(find_family_rule_conflict(&cfg, &DRIVERS, &std_s, &[], &r1, &claude).is_some());

    // Config-level lens_models is consulted before config-level Role(Verifier).
    let mut lens_cfg = multi_cfg();
    lens_cfg.lens_models.insert(
        VerifierLens::PlanReview,
        ov(DriverKind::CodexCli, "openai", "gpt-5.4"),
    );
    let clean = snap(Rigour::Standard, three_fams())?;
    let coord = ModelTarget::Role(RoleId::Coordinator);
    assert!(find_family_rule_conflict(&lens_cfg, &DRIVERS, &clean, &[], &coord, &gemini).is_none());
    let p_msg = find_family_rule_conflict(&lens_cfg, &DRIVERS, &clean, &[], &coord, &openai);
    assert!(
        p_msg
            .as_deref()
            .is_some_and(|m| m.contains("lens 'plan_review'")),
        "{p_msg:?}"
    );
    Ok(())
}

#[test]
fn effective_lens_and_member_models_honor_member_over_lens_over_role() -> R {
    let mut cfg = EffectiveConfig {
        default_model: Some(ov(DriverKind::CodexCli, "openai", "gpt-5.4")),
        ..EffectiveConfig::default()
    };
    cfg.lens_models.insert(
        VerifierLens::PlanReview,
        ov(DriverKind::Acp, "antigravity", "gemini-plan"),
    );
    let claude = choice(DriverKind::ClaudeCli, "anthropic", "claude-role");
    let gemini = choice(DriverKind::Acp, "antigravity", "gemini-lens");
    let openai = choice(DriverKind::CodexCli, "openai", "gpt-member");

    let base = effective_lens_models(&cfg, &DRIVERS, &[]);
    assert_eq!(base.len(), ALL_VERIFIER_LENSES.len());
    assert_eq!(base[&VerifierLens::PlanReview].model, "gemini-plan");
    assert_eq!(base[&VerifierLens::DiffReview].model, "gpt-5.4");
    assert_eq!(base[&VerifierLens::BlindJudge].driver, DriverKind::CodexCli);

    // Order in reassignments does not weaken Member > Lens > Role precedence.
    let pins = vec![
        pin(
            ModelTarget::Member(MemberName::parse("judge-1-1")?),
            &openai,
        ),
        pin(ModelTarget::Lens(VerifierLens::BlindJudge), &gemini),
        pin(ModelTarget::Role(RoleId::Verifier), &claude),
    ];
    let pinned = effective_lens_models(&cfg, &DRIVERS, &pins);
    assert_eq!(pinned.len(), ALL_VERIFIER_LENSES.len());
    assert_eq!(pinned[&VerifierLens::BlindJudge].model, "gemini-lens");
    assert_eq!(pinned[&VerifierLens::DiffReview].model, "claude-role");
    assert_eq!(pinned[&VerifierLens::PlanReview].model, "claude-role");
    assert!(pinned.values().all(|e| e.reassigned));

    let members = vec![
        member_row(
            "judge-1-1",
            RoleId::Verifier,
            Some(VerifierLens::BlindJudge),
            "anthropic",
            "old",
        )?,
        member_row(
            "judge-1-2",
            RoleId::Verifier,
            Some(VerifierLens::BlindJudge),
            "anthropic",
            "old",
        )?,
        member_row(
            "review-t1",
            RoleId::Verifier,
            Some(VerifierLens::DiffReview),
            "anthropic",
            "old",
        )?,
        member_row("build-t1", RoleId::Builder, None, "openai", "gpt-5.4")?,
    ];
    let eff = effective_member_models(&cfg, &DRIVERS, &members, &pins);
    assert_eq!(eff[&MemberName::parse("judge-1-1")?].model, "gpt-member");
    assert_eq!(eff[&MemberName::parse("judge-1-2")?].model, "gemini-lens");
    assert_eq!(eff[&MemberName::parse("review-t1")?].model, "claude-role");
    let builder = &eff[&MemberName::parse("build-t1")?];
    assert_eq!(builder.model, "gpt-5.4");
    assert!(!builder.reassigned);
    Ok(())
}

#[test]
fn plan_conflicts_follow_kickoff_and_coordinator_pin_precedence() -> R {
    let mut cfg = multi_cfg();
    cfg.role_models.insert(
        RoleId::SpecAuthor,
        ov(DriverKind::CodexCli, "openai", "gpt-plan"),
    );
    let mut s = snap(Rigour::Standard, three_fams())?;
    let claude = choice(DriverKind::ClaudeCli, "anthropic", "sonnet");
    let gemini = choice(DriverKind::Acp, "antigravity", "gemini-pro");
    let openai = choice(DriverKind::CodexCli, "openai", "gpt-plan");
    let coord = ModelTarget::Role(RoleId::Coordinator);
    let author = ModelTarget::Role(RoleId::SpecAuthor);
    let member = ModelTarget::Member(MemberName::coordinator());
    let lens = ModelTarget::Lens(VerifierLens::PlanReview);
    let reviewer = ModelTarget::Member(MemberName::parse("plan-review")?);
    let conflicts = |s: &RunSnapshot, target: &ModelTarget, c: &ModelChoice| {
        find_family_rule_conflict(&cfg, &DRIVERS, s, &[], target, c).is_some()
    };
    for target in [&lens, &reviewer, &ModelTarget::Role(RoleId::Verifier)] {
        assert!(conflicts(&s, target, &openai));
    }
    assert!(!conflicts(&s, &lens, &claude));
    for target in [&coord, &author, &member] {
        assert!(conflicts(&s, target, &gemini));
    }
    s.model_reassignments.push(pin(author.clone(), &claude));
    assert!(conflicts(&s, &lens, &claude));
    s.model_reassignments.push(pin(coord.clone(), &openai));
    assert!(!conflicts(&s, &author, &gemini));
    assert!(conflicts(&s, &reviewer, &openai));
    s.model_reassignments.push(pin(member, &claude));
    assert!(!conflicts(&s, &lens, &openai));
    assert!(conflicts(&s, &lens, &claude));
    assert!(!conflicts(&s, &coord, &gemini));
    Ok(())
}

#[test]
fn kickoff_fallback_and_member_permissions() -> R {
    use crate::model_router::RouteRequest;
    let mut cfg = multi_cfg();
    let s = snap(Rigour::Standard, three_fams())?;
    let req = RouteRequest::author(RoleId::Coordinator, None);
    assert_eq!(
        req.route_kickoff(&cfg, &DRIVERS, &s)?.model,
        "claude-default"
    );
    cfg.role_models.insert(
        RoleId::Coordinator,
        ov(DriverKind::ClaudeCli, "anthropic", "claude-ops"),
    );
    cfg.role_models.insert(
        RoleId::SpecAuthor,
        ov(DriverKind::CodexCli, "openai", "gpt-plan"),
    );
    let planner = req.route_kickoff(&cfg, &DRIVERS, &s)?;
    assert_eq!(planner.model, "gpt-plan");
    let record = member_row(
        "coordinator",
        req.role,
        None,
        &planner.provider,
        &planner.model,
    )?;
    let tools = crate::mcp_tools::allowed_tools(&record);
    assert!(tools.contains(&"submit_spec_brief") && tools.contains(&"submit_plan"));
    assert!(!tools.contains(&"submit_spec"));
    assert_eq!(
        req.route_kickoff(&cfg, &DRIVERS[..2], &s)?.model,
        "claude-ops"
    );
    cfg.role_models.insert(
        RoleId::Builder,
        ov(DriverKind::CodexCli, "openai", "gpt-build"),
    );
    assert_eq!(req.route_kickoff(&cfg, &DRIVERS, &s)?.model, "claude-ops");
    let pinned = RouteRequest::author(RoleId::Coordinator, Some(&planner));
    assert_eq!(pinned.route_kickoff(&cfg, &DRIVERS, &s)?, planner);
    Ok(())
}

#[test]
fn runtime_planner_and_locked_builder_pins() -> R {
    use crate::model_router::{RouteRequest, route};
    let mut cfg = multi_cfg();
    cfg.role_models.clear();
    let mut s = snap(Rigour::Formal, three_fams())?;
    let gemini = choice(DriverKind::Acp, "antigravity", "gemini-pro");
    let claude = choice(DriverKind::ClaudeCli, "anthropic", "sonnet");
    s.model_reassignments
        .push(pin(ModelTarget::Role(RoleId::SpecAuthor), &gemini));
    for (pinned, expected) in [(None, &gemini), (Some(&claude), &claude)] {
        let req = RouteRequest::author(RoleId::Coordinator, pinned);
        assert_eq!(&req.route_kickoff(&cfg, &DRIVERS, &s)?, expected);
    }
    let mut builder = RouteRequest::author(RoleId::Builder, Some(&gemini));
    builder.avoid_family = Some(&gemini.family);
    assert_eq!(route(&cfg, &DRIVERS, &builder)?, gemini);
    Ok(())
}

#[test]
fn planning_checks_builder_avoidance_and_recorded_kickoff() -> R {
    let mut cfg = multi_cfg();
    cfg.role_models.insert(
        RoleId::Builder,
        ov(DriverKind::CodexCli, "openai", "gpt-build"),
    );
    let mut s = snap(Rigour::Standard, three_fams())?;
    let claude = choice(DriverKind::ClaudeCli, "anthropic", "sonnet");
    let openai = choice(DriverKind::CodexCli, "openai", "gpt-plan");
    let author = ModelTarget::Role(RoleId::SpecAuthor);
    let lens = ModelTarget::Lens(VerifierLens::PlanReview);
    s.model_reassignments.push(pin(lens.clone(), &claude));
    assert!(find_family_rule_conflict(&cfg, &DRIVERS, &s, &[], &author, &openai).is_some());
    s.model_reassignments.clear();
    s.model_reassignments.push(pin(author, &openai));
    assert!(find_family_rule_conflict(&cfg, &DRIVERS, &s, &[], &lens, &claude).is_some());
    let members = [member_row(
        "coordinator",
        RoleId::Coordinator,
        None,
        "openai",
        "gpt-failover",
    )?];
    for target in [lens, ModelTarget::Member(MemberName::parse("plan-review")?)] {
        assert!(
            find_family_rule_conflict(&cfg, &DRIVERS, &s, &members, &target, &openai).is_some()
        );
        assert!(
            find_family_rule_conflict(&cfg, &DRIVERS, &s, &members, &target, &claude).is_none()
        );
    }
    Ok(())
}

#[test]
fn pending_kickoff_uses_new_planning_pins() -> R {
    let cfg = multi_cfg();
    let mut s = snap(Rigour::Standard, three_fams())?;
    s.held
        .push(swarm_core::scheduler::SchedulerAction::kickoff());
    let rows = [member_row(
        "coordinator",
        RoleId::Coordinator,
        None,
        "openai",
        "gpt-plan",
    )?];
    let lens = ModelTarget::Lens(VerifierLens::PlanReview);
    let claude = choice(DriverKind::ClaudeCli, "anthropic", "sonnet");
    let old = choice(DriverKind::CodexCli, "openai", "gpt-plan");
    for target in [
        ModelTarget::Role(RoleId::SpecAuthor),
        ModelTarget::Role(RoleId::Coordinator),
        ModelTarget::Member(MemberName::coordinator()),
    ] {
        s.model_reassignments = vec![pin(target, &claude)];
        assert!(find_family_rule_conflict(&cfg, &DRIVERS, &s, &rows, &lens, &claude).is_some());
        assert!(find_family_rule_conflict(&cfg, &DRIVERS, &s, &rows, &lens, &old).is_none());
    }
    Ok(())
}
