//! A bound route has already tried every usable model in its family.
use super::{RunCtx, SchedulerAction, SchedulerEvent, TurnSpec, VerifierLens};
use crate::model_router::{ModelChoice, configured_models};

impl RunCtx {
    pub(crate) async fn rotate_exhausted_judge(
        &self,
        spec: &TurnSpec,
        local: &[ModelChoice],
    ) -> bool {
        let SchedulerAction::StartBlindCouncil { round_id, .. } = &spec.step else {
            return false;
        };
        let Some(from) = &spec.want_family else {
            return false;
        };
        if spec.lens != Some(VerifierLens::BlindJudge) {
            return false;
        }
        let pool = configured_models(&self.config, &self.available);
        for to in self.snap().healthy_families {
            let Some(round) = super::active_round(self, round_id) else {
                return false;
            };
            if round.expected_judges.iter().any(|(_, f)| *f == to) {
                continue;
            }
            let excluded = self.verifier_exclusions(local);
            if !pool.iter().any(|m| {
                m.family == to
                    && self.available.contains(&m.driver)
                    && !excluded.iter().any(|x| x.same_model(m))
            }) {
                continue;
            }
            // Scheduler validates the old binding and target uniqueness atomically.
            // A sibling can claim this candidate first. Try remaining families.
            if self
                .submit(SchedulerEvent::CouncilJudgeFamilyRotated {
                    round_id: round_id.clone(),
                    judge: spec.member.clone(),
                    from_family: from.clone(),
                    to_family: to,
                })
                .await
                .is_ok()
            {
                return true;
            }
        }
        false
    }
}
