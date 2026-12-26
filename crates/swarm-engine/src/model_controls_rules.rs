//! Cross-family separation rule checks for runtime model reassignment.

use std::collections::BTreeMap;

use swarm_core::config::EffectiveConfig;
use swarm_core::controls::{EffectiveModelEntry, ModelReassignment, ModelTarget};
use swarm_core::ids::MemberName;
use swarm_core::ports::DriverKind;
use swarm_core::scheduler::{RunSnapshot, council_judge_family_conflict};
use swarm_core::types::{
    MemberRecord, ModelFamily, Rigour, RoleId, VerifierLens, classify_model_family,
};

use crate::model_controls::effective_role_models;
use crate::model_router::{ModelChoice, RouteRequest, choice_for_reassignment};

const fn diff_review_separated(rigour: Rigour) -> bool {
    rigour.requires_ticket_review() || matches!(rigour, Rigour::Standard)
}

fn family_conflict(target_desc: &str, choice: &ModelChoice, peer_desc: &str) -> String {
    format!(
        "cross-family author/verifier rule: assigning {target_desc} to {}/{} \
         would share family {:?} with {peer_desc}",
        choice.provider, choice.model, choice.family
    )
}

/// Author roles requiring cross-family separation from verifiers under `rigour`, paired with
/// their author member prefix, verifier member prefix (exact if no `-`), verifier lens, and
/// whether separation applies under `rigour`.
fn separation_rules(
    rigour: Rigour,
    independent_spec: bool,
) -> [(RoleId, &'static str, &'static str, VerifierLens, bool); 2] {
    [
        (
            RoleId::Builder,
            "build-",
            "review-",
            VerifierLens::DiffReview,
            diff_review_separated(rigour),
        ),
        (
            RoleId::SpecAuthor,
            "spec-",
            "specrev-",
            VerifierLens::SpecReview,
            independent_spec,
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

pub(super) fn find_family_rule_conflict(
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
    if snap.rigour.requires_plan_review()
        && let Some(rule) = planning_conflict(config, available, snap, members, target, choice)
    {
        return Some(rule);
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

fn pending_author_turn(snap: &RunSnapshot) -> bool {
    let reruns = snap
        .decisions
        .iter()
        .filter(|card| card.status == swarm_core::gates::DecisionStatus::Pending)
        .flat_map(|card| card.reruns.iter().map(|r| &r.action));
    snap.held.iter().chain(reruns).any(|action| {
        matches!(action, swarm_core::scheduler::SchedulerAction::WakeCoordinatorKickoff { draft, feedback }
            if draft.is_empty() || feedback.as_deref().is_some_and(|f|
                !f.starts_with(crate::coordinator::RECHECK_FEEDBACK_PREFIX)))
    })
}

fn planning_conflict(
    config: &EffectiveConfig,
    available: &[DriverKind],
    snap: &RunSnapshot,
    members: &[MemberRecord],
    target: &ModelTarget,
    choice: &ModelChoice,
) -> Option<String> {
    let coordinator = MemberName::coordinator();
    let review = VerifierLens::PlanReview;
    let reviewer = MemberName::parse("plan-review").ok()?;
    let member_pin = snap.active_member_reassignment(&coordinator);
    let coordinator_pin = member_pin.or_else(|| snap.active_role_reassignment(RoleId::Coordinator));
    let reviewing = match target {
        ModelTarget::Lens(VerifierLens::PlanReview) | ModelTarget::Role(RoleId::Verifier) => true,
        ModelTarget::Member(m) if m == &reviewer => true,
        ModelTarget::Member(m) if m == &coordinator => false,
        ModelTarget::Role(RoleId::Coordinator) if member_pin.is_none() => false,
        ModelTarget::Role(RoleId::SpecAuthor) if coordinator_pin.is_none() => false,
        _ => return None,
    };
    let req = RouteRequest::author(RoleId::Coordinator, None);
    let planner;
    let effective = if matches!(target, ModelTarget::Role(RoleId::SpecAuthor)) {
        planner = req
            .kickoff_with_planner(config, available, snap, Some(choice.clone()))
            .ok()?;
        &planner
    } else {
        choice
    };
    let (label, family) = if reviewing {
        let family = members
            .iter()
            .find(|m| m.name == coordinator)
            .filter(|_| !pending_author_turn(snap))
            .map(|m| classify_model_family(&m.provider, &m.model))
            .or_else(|| {
                let pin = coordinator_pin.map(|r| choice_for_reassignment(config, available, r));
                RouteRequest::author(RoleId::Coordinator, pin.as_ref())
                    .route_kickoff(config, available, snap)
                    .ok()
                    .map(|m| m.family)
            })?;
        ("coordinator".to_owned(), family)
    } else if let Some(pin) = snap.active_member_reassignment(&reviewer) {
        ("member 'plan-review'".to_owned(), pin.family.clone())
    } else {
        let roles = effective_role_models(config, available, &snap.model_reassignments);
        counterpart_verifier_pin(config, available, snap, &roles, review)?
    };
    (family == effective.family).then(|| family_conflict(&target.to_string(), effective, &label))
}

fn find_lens_conflict(
    config: &EffectiveConfig,
    available: &[DriverKind],
    snap: &RunSnapshot,
    lens: VerifierLens,
    choice: &ModelChoice,
) -> Option<String> {
    let (author, author_pat, _, _, needed) =
        separation_rules(snap.rigour, snap.requires_independent_spec())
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
    let rules = separation_rules(snap.rigour, snap.requires_independent_spec());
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
    let verifier_pin =
        counterpart_verifier_pin(config, available, snap, &role_models, verifier_lens);
    if let Some((peer_label, fam)) = verifier_pin
        && fam == choice.family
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

fn counterpart_verifier_pin(
    config: &EffectiveConfig,
    available: &[DriverKind],
    snap: &RunSnapshot,
    role_models: &BTreeMap<RoleId, EffectiveModelEntry>,
    lens: VerifierLens,
) -> Option<(String, ModelFamily)> {
    let lens_label = || format!("lens '{lens}'");
    if let Some(r) = snap.active_lens_reassignment(lens) {
        return Some((lens_label(), r.family.clone()));
    }
    if let Some(r) = snap.active_role_reassignment(RoleId::Verifier) {
        return Some(("role 'verifier'".to_owned(), r.family.clone()));
    }
    if let Some(o) = config
        .lens_models
        .get(&lens)
        .filter(|o| available.contains(&o.driver))
    {
        return Some((lens_label(), classify_model_family(&o.provider, &o.model)));
    }
    role_models
        .get(&RoleId::Verifier)
        .map(|m| ("role 'verifier'".to_owned(), m.family.clone()))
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
                .or_else(|| {
                    lens.and_then(|l| config.lens_models.get(&l))
                        .filter(|o| available.contains(&o.driver))
                        .map(|o| classify_model_family(&o.provider, &o.model))
                })
                .or_else(|| role_models.get(&fallback).map(|e| e.family.clone()))
        };
    let (peer_name, fallback_role, peer_lens, label) = if let Some(t) = raw
        .strip_prefix("review-")
        .filter(|_| diff_review_separated(snap.rigour))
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
        .filter(|_| diff_review_separated(snap.rigour))
    {
        let r = format!("review-{t}");
        let label = format!("diff reviewer '{r}'");
        (r, RoleId::Verifier, Some(VerifierLens::DiffReview), label)
    } else if let Some(t) = raw
        .strip_prefix("specrev-")
        .filter(|_| snap.requires_independent_spec())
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
            .filter(|_| snap.requires_independent_spec())?;
        let r = format!("specrev-{t}");
        let label = format!("spec reviewer '{r}'");
        (r, RoleId::Verifier, Some(VerifierLens::SpecReview), label)
    };
    lookup(&peer_name, fallback_role, peer_lens).map(|f| (label, f))
}
