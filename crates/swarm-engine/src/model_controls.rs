//! Runtime model reassignment validation (reusing `model_router` rules) and effective
//! model reporting for roles and named members.

use std::collections::BTreeMap;

use swarm_core::config::EffectiveConfig;
use swarm_core::controls::{EffectiveModelEntry, ModelReassignment, ModelTarget};
use swarm_core::ids::MemberName;
use swarm_core::ports::DriverKind;
use swarm_core::scheduler::{RunSnapshot, council_judge_family_conflict};
use swarm_core::types::{MemberRecord, ModelFamily, RoleId, classify_model_family};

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
            if let Some((peer_label, peer_family)) =
                member_counterpart_family(config, available, snap, members, member)
                && peer_family == choice.family
            {
                return Some(format!(
                    "cross-family author/verifier rule: assigning '{member}' to {}/{} \
                     would share family {:?} with {peer_label}",
                    choice.provider, choice.model, choice.family
                ));
            }
            None
        }
        ModelTarget::Role(role) => find_role_conflict(config, available, snap, *role, choice),
    }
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
    match role {
        RoleId::Verifier => {
            let authors = [
                (RoleId::Builder, snap.rigour.requires_ticket_review()),
                (RoleId::SpecAuthor, snap.rigour.requires_spec()),
                (RoleId::Coordinator, snap.rigour.requires_plan_review()),
            ];
            for (author, needed) in authors {
                if needed
                    && role_models
                        .get(&author)
                        .is_some_and(|m| m.family == choice.family)
                {
                    return Some(format!(
                        "cross-family author/verifier rule: assigning role 'verifier' to {}/{} \
                         would share family {:?} with role '{author}'",
                        choice.provider, choice.model, choice.family
                    ));
                }
            }
            for (name, pin) in &member_pins {
                let raw = name.as_str();
                let conflicts = (raw.starts_with("build-") && snap.rigour.requires_ticket_review())
                    || (raw.starts_with("spec-") && snap.rigour.requires_spec())
                    || (raw == "coordinator" && snap.rigour.requires_plan_review());
                if conflicts && pin.family == choice.family {
                    return Some(format!(
                        "cross-family author/verifier rule: assigning role 'verifier' to {}/{} \
                         would share family {:?} with member '{name}'",
                        choice.provider, choice.model, choice.family
                    ));
                }
            }
        }
        RoleId::Builder | RoleId::SpecAuthor | RoleId::Coordinator => {
            let needs_sep = match role {
                RoleId::Builder => snap.rigour.requires_ticket_review(),
                RoleId::SpecAuthor => snap.rigour.requires_spec(),
                RoleId::Coordinator => snap.rigour.requires_plan_review(),
                RoleId::Verifier => false,
            };
            if needs_sep {
                if role_models
                    .get(&RoleId::Verifier)
                    .is_some_and(|m| m.family == choice.family)
                {
                    return Some(format!(
                        "cross-family author/verifier rule: assigning role '{role}' to {}/{} \
                         would share family {:?} with role 'verifier'",
                        choice.provider, choice.model, choice.family
                    ));
                }
                for (name, pin) in &member_pins {
                    let raw = name.as_str();
                    let matches_verifier = match role {
                        RoleId::Builder => raw.starts_with("review-"),
                        RoleId::SpecAuthor => raw.starts_with("specrev-"),
                        RoleId::Coordinator => raw == "plan-review",
                        RoleId::Verifier => false,
                    };
                    if matches_verifier && pin.family == choice.family {
                        return Some(format!(
                            "cross-family author/verifier rule: assigning role '{role}' to {}/{} \
                             would share family {:?} with verifier '{name}'",
                            choice.provider, choice.model, choice.family
                        ));
                    }
                }
            }
        }
    }
    None
}

fn active_member_pins(
    reassignments: &[ModelReassignment],
) -> BTreeMap<MemberName, &ModelReassignment> {
    let mut out = BTreeMap::new();
    for r in reassignments {
        if let ModelTarget::Member(member) = &r.target {
            out.insert(member.clone(), r);
        }
    }
    out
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
    let lookup_member = |name: &str, fallback_role: RoleId| -> Option<ModelFamily> {
        if let Some(r) = snap
            .model_reassignments
            .iter()
            .rev()
            .find(|r| matches!(&r.target, ModelTarget::Member(m) if m.as_str() == name))
        {
            return Some(r.family.clone());
        }
        if let Some(r) = snap.active_role_reassignment(fallback_role) {
            return Some(r.family.clone());
        }
        if let Some(m) = members.iter().find(|m| m.name.as_str() == name) {
            return Some(classify_model_family(&m.provider, &m.model));
        }
        role_models.get(&fallback_role).map(|e| e.family.clone())
    };
    if raw == "plan-review" && snap.rigour.requires_plan_review() {
        return lookup_member("coordinator", RoleId::Coordinator)
            .map(|f| ("coordinator".to_owned(), f));
    }
    if raw == "coordinator" && snap.rigour.requires_plan_review() {
        return lookup_member("plan-review", RoleId::Verifier)
            .map(|f| ("plan reviewer 'plan-review'".to_owned(), f));
    }
    if let Some(ticket) = raw.strip_prefix("review-")
        && snap.rigour.requires_ticket_review()
    {
        let builder = snap
            .ticket_builders
            .iter()
            .find(|(id, _)| id.as_str() == ticket)
            .map_or_else(|| format!("build-{ticket}"), |(_, b)| b.as_str().to_owned());
        return lookup_member(&builder, RoleId::Builder)
            .map(|f| (format!("builder '{builder}'"), f));
    }
    if let Some(ticket) = raw.strip_prefix("build-")
        && snap.rigour.requires_ticket_review()
    {
        let reviewer = format!("review-{ticket}");
        return lookup_member(&reviewer, RoleId::Verifier)
            .map(|f| (format!("diff reviewer '{reviewer}'"), f));
    }
    if let Some(ticket) = raw.strip_prefix("specrev-")
        && snap.rigour.requires_spec()
    {
        let author = snap
            .specs
            .iter()
            .rev()
            .find(|s| s.ticket_id.as_str() == ticket)
            .map_or_else(
                || format!("spec-{ticket}"),
                |s| s.author.as_str().to_owned(),
            );
        return lookup_member(&author, RoleId::SpecAuthor)
            .map(|f| (format!("spec author '{author}'"), f));
    }
    if let Some(ticket) = raw.strip_prefix("spec-")
        && snap.rigour.requires_spec()
    {
        let reviewer = format!("specrev-{ticket}");
        return lookup_member(&reviewer, RoleId::Verifier)
            .map(|f| (format!("spec reviewer '{reviewer}'"), f));
    }
    None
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

/// Current effective model per named member (registered members + role and member reassignments).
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
            ModelTarget::Member(_) => None,
        })
        .collect();
    let mut out = BTreeMap::new();
    for m in members {
        if let Some(r) = role_pins.get(&m.role) {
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
