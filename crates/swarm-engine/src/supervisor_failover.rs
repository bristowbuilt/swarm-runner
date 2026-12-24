//! Only exhausted quota affects other verifier members.
use super::{
    EngineError, MemberName, MemberRecord, ModelChoice, RoleId, RunCtx, SchedulerEvent, TurnReply,
    TurnSpec,
};
use crate::context::lock;
use swarm_core::ports::{TurnOutcome, TurnStatus};
use swarm_drivers::{DriverError, recovery::FailureClass};

type FailedAttempt = (String, Result<TurnOutcome, DriverError>, MemberRecord);

impl RunCtx {
    pub(super) fn initial_excluded(&self, member: &MemberName) -> Vec<ModelChoice> {
        lock(&self.failover_excluded)
            .get(member)
            .cloned()
            .unwrap_or_default()
    }

    pub(super) fn exclude_failed_model(
        &self,
        spec: &TurnSpec,
        choice: &ModelChoice,
        class: FailureClass,
        local: &mut Vec<ModelChoice>,
    ) {
        if class == FailureClass::QuotaExhausted {
            let mut exhausted = lock(&self.quota_exhausted_models);
            if !exhausted.iter().any(|m| m.same_model(choice)) {
                exhausted.push(choice.clone());
            }
        }
        local.push(choice.clone());
        lock(&self.failover_excluded).insert(spec.member.clone(), local.clone());
    }

    pub(crate) fn verifier_exclusions(&self, local: &[ModelChoice]) -> Vec<ModelChoice> {
        let mut merged = lock(&self.quota_exhausted_models).clone();
        merged.extend_from_slice(local);
        merged
    }

    pub(super) async fn route_failed(
        &self,
        spec: &TurnSpec,
        local: &[ModelChoice],
        failed: Option<FailedAttempt>,
        err: EngineError,
    ) -> Result<Option<TurnReply>, EngineError> {
        let exhausted = if spec.role == RoleId::Verifier && matches!(err, EngineError::Preflight(_))
        {
            lock(&self.quota_exhausted_models)
                .iter()
                .find(|m| spec.want_family.as_ref().is_none_or(|f| f == &m.family))
                .cloned()
        } else {
            None
        };
        let quota_failure = failed.as_ref().is_none_or(|(_, result, _)| {
            swarm_drivers::recovery::classify_turn_failure(result)
                == Some(FailureClass::QuotaExhausted)
        });
        if exhausted.is_some() && quota_failure && self.rotate_exhausted_judge(spec, local).await {
            // judge_turn observes the committed family and rebuilds the entire pass.
            return Ok(None);
        }
        lock(&self.failover_excluded).remove(&spec.member);
        if let Some((step, result, record)) = failed {
            self.report_turn_failure(spec, &record, step, &result);
        } else if let Some(model) = exhausted {
            // A different member used the last available model before this dispatch.
            self.send(SchedulerEvent::TurnFailed {
                member: spec.member.clone(),
                step: format!("quota-{}-{}", spec.member, crate::time::short_uuid(8)),
                model: format!("{}/{}", model.provider, model.model),
                status: TurnStatus::QuotaExhausted,
                error: format!("Quota exhausted: {err}"),
                rerun: spec.step.clone(),
            });
        } else {
            return Err(err);
        }
        Ok(None)
    }
}
