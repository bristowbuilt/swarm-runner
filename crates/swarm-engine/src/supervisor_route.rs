//! Model selection only. Identity, session and permissions stay on the original turn.
use super::{EngineError, ModelChoice, RoleId, RunCtx, SchedulerAction, TurnSpec, VerifierLens};
use crate::model_router::{RouteRequest, choice_for_reassignment, route};

use swarm_core::controls::DecisionChoice;

impl RunCtx {
    pub(super) fn route_turn(
        &self,
        spec: &TurnSpec,
        exclude: &[ModelChoice],
        retry: Option<&ModelChoice>,
    ) -> Result<ModelChoice, EngineError> {
        if spec.role != RoleId::Verifier {
            return self.route_with_exclusions(spec, exclude);
        }
        let mut merged = self.verifier_exclusions(exclude);
        let result = self.route_with_exclusions(spec, &merged);
        if matches!(result, Err(EngineError::Preflight(_)))
            && exclude.is_empty()
            && let Some(model) = retry
        {
            merged.retain(|m| !m.same_model(model));
            return self.route_with_exclusions(spec, &merged);
        }
        result
    }

    pub(super) fn route_with_exclusions(
        &self,
        spec: &TurnSpec,
        exclude: &[ModelChoice],
    ) -> Result<ModelChoice, EngineError> {
        let snap = self.snap();
        let active = snap.active_model_reassignment(&spec.member, spec.role, spec.lens);
        let override_choice =
            active.map(|r| choice_for_reassignment(&self.config, &self.available, r));
        let author_override_matches = spec.role == RoleId::Verifier
            && spec.avoid_family.as_ref().is_some_and(|avoid| {
                snap.model_reassignments
                    .iter()
                    .any(|r| r.family_rule_override.is_some() && &r.family == avoid)
            });
        let override_family_rule =
            active.is_some_and(|r| r.family_rule_override.is_some()) || author_override_matches;
        let want_family = if spec.lens == Some(VerifierLens::BlindJudge) {
            snap.council
                .as_ref()
                .and_then(|c| c.expected_judges.iter().find(|(m, _)| m == &spec.member))
                .map(|(_, f)| f.clone())
                .or_else(|| spec.want_family.clone())
        } else {
            spec.want_family.clone()
        };
        let req = RouteRequest {
            role: spec.role,
            lens: spec.lens,
            avoid_family: spec.avoid_family.as_ref(),
            extra_avoid_families: &spec.extra_avoid_families,
            want_family: want_family.as_ref(),
            exclude,
            override_choice: override_choice.as_ref(),
            override_family_rule,
        };
        if spec.role == RoleId::Coordinator
            && matches!(spec.step, SchedulerAction::WakeCoordinatorKickoff { .. })
        {
            return req.route_kickoff(&self.config, &self.available, &snap);
        }
        route(&self.config, &self.available, &req)
    }

    pub(super) fn take_quota_retry(&self, spec: &TurnSpec) -> Option<ModelChoice> {
        let (step, model) = crate::context::lock(&self.quota_faults).remove(&spec.member)?;
        self.snap()
            .decisions
            .iter()
            .rev()
            .any(|card| {
                card.kind == swarm_core::gates::DecisionKind::EnvironmentFault
                    && card.status == swarm_core::gates::DecisionStatus::Approved
                    && is_quota_rerun(card.resolution_choice.as_deref())
                    && card
                        .reruns
                        .iter()
                        .any(|r| r.step == step && r.action == spec.step)
            })
            .then_some(model)
    }
}

fn is_quota_rerun(choice: Option<&str>) -> bool {
    matches!(
        DecisionChoice::parse_opt(choice),
        Ok(None | Some(DecisionChoice::Approve | DecisionChoice::Rerun))
    )
}

#[test]
fn quota_rerun_accepts_default_and_aliases_only() {
    assert!(is_quota_rerun(None));
    for choice in [
        "rerun",
        "re-run",
        "approve",
        "Approve & Resume",
        DecisionChoice::OPTION_RERUN,
    ] {
        assert!(is_quota_rerun(Some(choice)), "{choice}");
    }
    for choice in ["reassign", "cancel", "Proceed Without Judge", "unknown"] {
        assert!(!is_quota_rerun(Some(choice)), "{choice}");
    }
}
