//! Model selection only. Identity, session and permissions stay on the original turn.
use super::{EngineError, ModelChoice, RoleId, RunCtx, SchedulerAction, TurnSpec, VerifierLens};
use crate::model_router::{RouteRequest, choice_for_reassignment, route};

impl RunCtx {
    pub(super) fn route_turn(
        &self,
        spec: &TurnSpec,
        exclude: &[ModelChoice],
    ) -> Result<ModelChoice, EngineError> {
        let local = exclude;
        let merged;
        let exclude = if spec.role == RoleId::Verifier {
            merged = self.verifier_exclusions(exclude);
            &merged[..]
        } else {
            exclude
        };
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
        let result = route(&self.config, &self.available, &req);
        // After the owner fixes a provider, an explicit rerun of this exact faulted
        // step may retry its model if automatic routing has no candidate. Ordinary
        // resumes and other seats still see the full run exclusion set.
        if matches!(result, Err(EngineError::Preflight(_)))
            && spec.role == RoleId::Verifier
            && local.is_empty()
            && !exclude.is_empty()
            && snap.decisions.iter().rev().any(|card| {
                card.kind == swarm_core::gates::DecisionKind::EnvironmentFault
                    && card.status == swarm_core::gates::DecisionStatus::Approved
                    && card.resolution_choice.as_deref()
                        == Some(swarm_core::controls::DecisionChoice::OPTION_RERUN)
                    && card.reruns.iter().any(|r| r.action == spec.step)
            })
        {
            return route(
                &self.config,
                &self.available,
                &RouteRequest {
                    exclude: local,
                    ..req
                },
            );
        }
        result
    }
}
