//! Runtime model reassignment validation (reusing `model_router` rules) and effective
//! model reporting for roles and named members.

use std::collections::BTreeMap;

use swarm_core::config::EffectiveConfig;
use swarm_core::controls::{EffectiveModelEntry, ModelReassignment, ModelTarget};
use swarm_core::ids::MemberName;
use swarm_core::ports::DriverKind;
use swarm_core::scheduler::{RunSnapshot, council_judge_family_conflict};
use swarm_core::types::{
    MemberRecord, ModelFamily, Rigour, RoleId, VerifierLens, classify_model_family,
};

use crate::error::EngineError;
use crate::model_router::{ModelChoice, RouteRequest, configured_models, infer_driver, route};

/// Validates cross-family separation rules for reassigning `target` to `choice`.
/// Returns `Ok(None)` when no rule is broken, `Ok(Some(rule))` when `override_family_rule`
/// bypassed a rule, or `Err(Conflict)` naming the broken rule.
pub(crate) fn validate_reassignment(
    config: &EffectiveConfig,
    available: &[DriverKind],
    snap: &RunSnapshot,
    members: &[MemberRecord],
    target: &ModelTarget,
    choice: &ModelChoice,
    override_family_rule: bool,
) -> Result<Option<String>, EngineError> {
    let conflict = find_family_rule_conflict(config, available, snap, members, target, choice);
    match (conflict, override_family_rule) {
        (None, _) => Ok(None),
        (Some(rule), true) => Ok(Some(rule)),
        (Some(rule), false) => Err(EngineError::Conflict(format!(
            "{rule} (pass owner override to bypass)"
        ))),
    }
}

fn family_conflict(target_desc: &str, choice: &ModelChoice, peer_desc: &str) -> String {
    format!(
        "cross-family author/verifier rule: assigning {target_desc} to {}/{} \
         would share family {:?} with {peer_desc}",
        choice.provider, choice.model, choice.family
    )
}

const ALL_VERIFIER_LENSES: [VerifierLens; 5] = [
    VerifierLens::PlanReview,
    VerifierLens::SpecReview,
    VerifierLens::DiffReview,
    VerifierLens::BlindJudge,
    VerifierLens::TraceAudit,
];

/// Author roles requiring cross-family separation from verifiers under `rigour`, paired with
/// their author member prefix, verifier member prefix (exact if no `-`), and verifier lens.
fn separation_rules(
    rigour: Rigour,
) -> [(RoleId, &'static str, &'static str, VerifierLens, bool); 3] {
    [
        (
            RoleId::Builder,
            "build-",
            "review-",
            VerifierLens::DiffReview,
            rigour.requires_ticket_review(),
        ),
        (
            RoleId::SpecAuthor,
            "spec-",
            "specrev-",
            VerifierLens::SpecReview,
            rigour.requires_spec(),
        ),
        (
            RoleId::Coordinator,
            "coordinator",
            "plan-review",
            VerifierLens::PlanReview,
            rigour.requires_plan_review(),
        ),
    ]
}

fn matches_slot(name: &str, pattern: &str) -> bool {
    if pattern.ends_with('-') {
        name.starts_with(pattern)
    } else {
        name == pattern
    }
}

fn find_family_rule_conflict(
    config: &EffectiveConfig,
    available: &[DriverKind],
    snap: &RunSnapshot,
    members: &[MemberRecord],
    target: &ModelTarget,
    choice: &ModelChoice,
) -> Option<String> {
    if let Some(rule) = council_judge_family_conflict(
        snap,
        target,
        &choice.provider,
        &choice.model,
        &choice.family,
    ) {
        return Some(rule);
    }
    if snap.healthy_families.len() < 2 {
        return None;
    }
    match target {
        ModelTarget::Member(member) => {
            let (peer_label, peer_family) =
                member_counterpart_family(config, available, snap, members, member)?;
            (peer_family == choice.family)
                .then(|| family_conflict(&format!("'{member}'"), choice, &peer_label))
        }
        ModelTarget::Lens(lens) => find_lens_conflict(config, available, snap, *lens, choice),
        ModelTarget::Role(role) => find_role_conflict(config, available, snap, *role, choice),
    }
}

fn find_lens_conflict(
    config: &EffectiveConfig,
    available: &[DriverKind],
    snap: &RunSnapshot,
    lens: VerifierLens,
    choice: &ModelChoice,
) -> Option<String> {
    let (author, author_pat, _, _, needed) = separation_rules(snap.rigour)
        .into_iter()
        .find(|(_, _, _, l, _)| *l == lens)?;
    if !needed {
        return None;
    }
    let role_models = effective_role_models(config, available, &snap.model_reassignments);
    let member_pins = active_member_pins(&snap.model_reassignments);
    let target_desc = format!("lens '{lens}'");
    if role_models
        .get(&author)
        .is_some_and(|m| m.family == choice.family)
    {
        return Some(family_conflict(
            &target_desc,
            choice,
            &format!("role '{author}'"),
        ));
    }
    for (name, pin) in &member_pins {
        if matches_slot(name.as_str(), author_pat) && pin.family == choice.family {
            return Some(family_conflict(
                &target_desc,
                choice,
                &format!("member '{name}'"),
            ));
        }
    }
    None
}

fn find_role_conflict(
    config: &EffectiveConfig,
    available: &[DriverKind],
    snap: &RunSnapshot,
    role: RoleId,
    choice: &ModelChoice,
) -> Option<String> {
    let role_models = effective_role_models(config, available, &snap.model_reassignments);
    let member_pins = active_member_pins(&snap.model_reassignments);
    let rules = separation_rules(snap.rigour);
    let target_desc = format!("role '{role}'");
    if role == RoleId::Verifier {
        for (author, _, _, _, needed) in rules {
            if needed
                && role_models
                    .get(&author)
                    .is_some_and(|m| m.family == choice.family)
            {
                return Some(family_conflict(
                    &target_desc,
                    choice,
                    &format!("role '{author}'"),
                ));
            }
        }
        for (name, pin) in &member_pins {
            let conflicts = rules
                .iter()
                .any(|(_, pat, _, _, needed)| *needed && matches_slot(name.as_str(), pat));
            if conflicts && pin.family == choice.family {
                return Some(family_conflict(
                    &target_desc,
                    choice,
                    &format!("member '{name}'"),
                ));
            }
        }
        return None;
    }
    let (_, _, verifier_pat, verifier_lens, needed) =
        rules.into_iter().find(|(r, _, _, _, _)| *r == role)?;
    if !needed {
        return None;
    }
    let verifier_pin = snap
        .active_lens_reassignment(verifier_lens)
        .map(|r| (format!("lens '{verifier_lens}'"), &r.family))
        .or_else(|| {
            role_models
                .get(&RoleId::Verifier)
                .map(|m| ("role 'verifier'".to_owned(), &m.family))
        });
    if let Some((peer_label, fam)) = verifier_pin
        && *fam == choice.family
    {
        return Some(family_conflict(&target_desc, choice, &peer_label));
    }
    for (name, pin) in &member_pins {
        if matches_slot(name.as_str(), verifier_pat) && pin.family == choice.family {
            return Some(family_conflict(
                &target_desc,
                choice,
                &format!("verifier '{name}'"),
            ));
        }
    }
    None
}

fn active_member_pins(
    reassignments: &[ModelReassignment],
) -> BTreeMap<MemberName, &ModelReassignment> {
    reassignments
        .iter()
        .filter_map(|r| match &r.target {
            ModelTarget::Member(member) => Some((member.clone(), r)),
            ModelTarget::Lens(_) | ModelTarget::Role(_) => None,
        })
        .collect()
}

fn member_counterpart_family(
    config: &EffectiveConfig,
    available: &[DriverKind],
    snap: &RunSnapshot,
    members: &[MemberRecord],
    member: &MemberName,
) -> Option<(String, ModelFamily)> {
    let raw = member.as_str();
    let role_models = effective_role_models(config, available, &snap.model_reassignments);
    let lookup =
        |name: &str, fallback: RoleId, lens: Option<VerifierLens>| -> Option<ModelFamily> {
            snap.model_reassignments
                .iter()
                .rev()
                .find(|r| matches!(&r.target, ModelTarget::Member(m) if m.as_str() == name))
                .or_else(|| lens.and_then(|l| snap.active_lens_reassignment(l)))
                .or_else(|| snap.active_role_reassignment(fallback))
                .map(|r| r.family.clone())
                .or_else(|| {
                    members
                        .iter()
                        .find(|m| m.name.as_str() == name)
                        .map(|m| classify_model_family(&m.provider, &m.model))
                })
                .or_else(|| role_models.get(&fallback).map(|e| e.family.clone()))
        };
    let (peer_name, fallback_role, peer_lens, label) =
        if raw == "plan-review" && snap.rigour.requires_plan_review() {
            (
                "coordinator".to_owned(),
                RoleId::Coordinator,
                None,
                "coordinator".to_owned(),
            )
        } else if raw == "coordinator" && snap.rigour.requires_plan_review() {
            (
                "plan-review".to_owned(),
                RoleId::Verifier,
                Some(VerifierLens::PlanReview),
                "plan reviewer 'plan-review'".to_owned(),
            )
        } else if let Some(t) = raw
            .strip_prefix("review-")
            .filter(|_| snap.rigour.requires_ticket_review())
        {
            let b = snap
                .ticket_builders
                .iter()
                .find(|(id, _)| id.as_str() == t)
                .map_or_else(|| format!("build-{t}"), |(_, b)| b.as_str().to_owned());
            let label = format!("builder '{b}'");
            (b, RoleId::Builder, None, label)
        } else if let Some(t) = raw
            .strip_prefix("build-")
            .filter(|_| snap.rigour.requires_ticket_review())
        {
            let r = format!("review-{t}");
            let label = format!("diff reviewer '{r}'");
            (r, RoleId::Verifier, Some(VerifierLens::DiffReview), label)
        } else if let Some(t) = raw
            .strip_prefix("specrev-")
            .filter(|_| snap.rigour.requires_spec())
        {
            let a = snap
                .specs
                .iter()
                .rev()
                .find(|s| s.ticket_id.as_str() == t)
                .map_or_else(|| format!("spec-{t}"), |s| s.author.as_str().to_owned());
            let label = format!("spec author '{a}'");
            (a, RoleId::SpecAuthor, None, label)
        } else {
            let t = raw
                .strip_prefix("spec-")
                .filter(|_| snap.rigour.requires_spec())?;
            let r = format!("specrev-{t}");
            let label = format!("spec reviewer '{r}'");
            (r, RoleId::Verifier, Some(VerifierLens::SpecReview), label)
        };
    lookup(&peer_name, fallback_role, peer_lens).map(|f| (label, f))
}

fn entry_from_reassignment(r: &ModelReassignment) -> EffectiveModelEntry {
    EffectiveModelEntry {
        driver: r.driver,
        provider: r.provider.clone(),
        model: r.model.clone(),
        family: r.family.clone(),
        reassigned: true,
    }
}

/// Current effective model per role (combining launch config and runtime reassignments).
pub(crate) fn effective_role_models(
    config: &EffectiveConfig,
    available: &[DriverKind],
    reassignments: &[ModelReassignment],
) -> BTreeMap<RoleId, EffectiveModelEntry> {
    let mut out = BTreeMap::new();
    for role in [
        RoleId::Coordinator,
        RoleId::SpecAuthor,
        RoleId::Builder,
        RoleId::Verifier,
    ] {
        if let Some(r) = reassignments
            .iter()
            .rev()
            .find(|r| r.target == ModelTarget::Role(role))
        {
            out.insert(role, entry_from_reassignment(r));
            continue;
        }
        let req = RouteRequest {
            role,
            lens: None,
            blinded: false,
            avoid_family: None,
            want_family: None,
            exclude: &[],
            override_choice: None,
            override_family_rule: false,
        };
        if let Ok(choice) = route(config, available, &req) {
            out.insert(
                role,
                EffectiveModelEntry {
                    driver: choice.driver,
                    provider: choice.provider,
                    model: choice.model,
                    family: choice.family,
                    reassigned: false,
                },
            );
        }
    }
    out
}

/// Current effective model per verifier lens (`Lens` pin > `Role(Verifier)` pin > config).
pub(crate) fn effective_lens_models(
    config: &EffectiveConfig,
    available: &[DriverKind],
    reassignments: &[ModelReassignment],
) -> BTreeMap<VerifierLens, EffectiveModelEntry> {
    let mut out = BTreeMap::new();
    let role_pin = reassignments
        .iter()
        .rev()
        .find(|r| r.target == ModelTarget::Role(RoleId::Verifier));
    for lens in ALL_VERIFIER_LENSES {
        if let Some(r) = reassignments
            .iter()
            .rev()
            .find(|r| r.target == ModelTarget::Lens(lens))
            .or(role_pin)
        {
            out.insert(lens, entry_from_reassignment(r));
            continue;
        }
        let req = RouteRequest {
            role: RoleId::Verifier,
            lens: Some(lens),
            blinded: lens == VerifierLens::BlindJudge,
            avoid_family: None,
            want_family: None,
            exclude: &[],
            override_choice: None,
            override_family_rule: false,
        };
        if let Ok(choice) = route(config, available, &req) {
            out.insert(
                lens,
                EffectiveModelEntry {
                    driver: choice.driver,
                    provider: choice.provider,
                    model: choice.model,
                    family: choice.family,
                    reassigned: false,
                },
            );
        }
    }
    out
}

/// Current effective model per named member (`Member` > `Lens` > `Role` > registered member).
pub(crate) fn effective_member_models(
    config: &EffectiveConfig,
    available: &[DriverKind],
    members: &[MemberRecord],
    reassignments: &[ModelReassignment],
) -> BTreeMap<MemberName, EffectiveModelEntry> {
    let pool = configured_models(config, available);
    let role_pins: BTreeMap<RoleId, &ModelReassignment> = reassignments
        .iter()
        .filter_map(|r| match r.target {
            ModelTarget::Role(role) => Some((role, r)),
            ModelTarget::Lens(_) | ModelTarget::Member(_) => None,
        })
        .collect();
    let lens_pins: BTreeMap<VerifierLens, &ModelReassignment> = reassignments
        .iter()
        .filter_map(|r| match r.target {
            ModelTarget::Lens(lens) => Some((lens, r)),
            ModelTarget::Role(_) | ModelTarget::Member(_) => None,
        })
        .collect();
    let mut out = BTreeMap::new();
    for m in members {
        if let Some(r) = m
            .lens
            .and_then(|l| lens_pins.get(&l))
            .or_else(|| role_pins.get(&m.role))
        {
            out.insert(m.name.clone(), entry_from_reassignment(r));
            continue;
        }
        let driver = pool
            .iter()
            .find(|c| c.provider == m.provider && c.model == m.model)
            .map(|c| c.driver)
            .or_else(|| infer_driver(&m.provider, &m.model, &pool, available).ok())
            .unwrap_or(DriverKind::ClaudeCli);
        out.insert(
            m.name.clone(),
            EffectiveModelEntry {
                driver,
                provider: m.provider.clone(),
                model: m.model.clone(),
                family: classify_model_family(&m.provider, &m.model),
                reassigned: false,
            },
        );
    }
    for r in reassignments {
        if let ModelTarget::Member(member) = &r.target {
            out.insert(member.clone(), entry_from_reassignment(r));
        }
    }
    out
}
