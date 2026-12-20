//! Runtime model reassignment validation (reusing `model_router` rules) and effective
//! model reporting for roles, verifier lenses, and named members.

use std::collections::BTreeMap;

use swarm_core::config::EffectiveConfig;
use swarm_core::controls::{EffectiveModelEntry, ModelReassignment, ModelTarget};
use swarm_core::ids::MemberName;
use swarm_core::ports::DriverKind;
use swarm_core::scheduler::RunSnapshot;
use swarm_core::types::{MemberRecord, RoleId, VerifierLens, classify_model_family};

use crate::error::EngineError;
use crate::model_router::{ModelChoice, RouteRequest, configured_models, infer_driver, route};

#[path = "model_controls_rules.rs"]
mod rules;

#[cfg(test)]
use rules::find_family_rule_conflict;

const ALL_VERIFIER_LENSES: [VerifierLens; 5] = [
    VerifierLens::PlanReview,
    VerifierLens::SpecReview,
    VerifierLens::DiffReview,
    VerifierLens::BlindJudge,
    VerifierLens::TraceAudit,
];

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
    let conflict =
        rules::find_family_rule_conflict(config, available, snap, members, target, choice);
    match (conflict, override_family_rule) {
        (None, _) => Ok(None),
        (Some(rule), true) => Ok(Some(rule)),
        (Some(rule), false) => Err(EngineError::Conflict(format!(
            "{rule} (pass owner override to bypass)"
        ))),
    }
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
            extra_avoid_families: &[],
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
            extra_avoid_families: &[],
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

#[cfg(test)]
#[path = "model_controls_tests.rs"]
mod tests;
