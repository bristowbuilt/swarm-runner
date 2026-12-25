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
        // For a blocked dispatch, identify the model this member would have used.
        // Another exhausted model may belong to an unrelated lens or pin.
        let exhausted = if spec.role == RoleId::Verifier && matches!(err, EngineError::Preflight(_))
        {
            let candidate = match &failed {
                Some((_, result, _))
                    if swarm_drivers::recovery::classify_turn_failure(result)
                        == Some(FailureClass::QuotaExhausted) =>
                {
                    local.last().cloned()
                }
                Some(_) => None,
                None => {
                    // A parked failover retains local exclusions but loses the attempt.
                    // Replay routing with only non-quota failures still excluded.
                    let mut other = local.to_vec();
                    {
                        let quota = lock(&self.quota_exhausted_models);
                        other.retain(|m| !quota.iter().any(|q| q.same_model(m)));
                    }
                    self.route_with_exclusions(spec, &other).ok()
                }
            };
            candidate.filter(|model| {
                lock(&self.quota_exhausted_models)
                    .iter()
                    .any(|m| m.same_model(model))
            })
        } else {
            None
        };
        if exhausted.is_some() && self.rotate_exhausted_judge(spec, local).await {
            // judge_turn observes the committed family and rebuilds the entire pass.
            return Ok(None);
        }
        lock(&self.failover_excluded).remove(&spec.member);
        if let Some((step, result, record)) = failed {
            if let Some(model) = exhausted {
                lock(&self.quota_faults).insert(spec.member.clone(), (step.clone(), model));
            }
            self.report_turn_failure(spec, &record, step, &result);
        } else if let Some(model) = exhausted {
            // A different member used the last available model before this dispatch.
            let error = format!("Quota exhausted: {err}");
            let id = self
                .store
                .record_turn_usage(&swarm_store::TurnUsageRow {
                    id: 0,
                    member: spec.member.clone(),
                    role: Some(spec.role),
                    ticket_id: spec.ticket_id.clone(),
                    provider: model.provider.clone(),
                    model: model.model.clone(),
                    usage: swarm_core::types::UsageMetrics::default(),
                    outcome: TurnStatus::QuotaExhausted,
                    final_text: String::new(),
                    error_message: Some(error.clone()),
                    review_coverage: None,
                    created_at_utc: crate::time::now_utc(),
                })
                .await?;
            let step = format!("turn-{id}");
            lock(&self.quota_faults).insert(spec.member.clone(), (step.clone(), model.clone()));
            self.send(SchedulerEvent::TurnFailed {
                member: spec.member.clone(),
                step,
                model: format!("{}/{}", model.provider, model.model),
                status: TurnStatus::QuotaExhausted,
                error,
                rerun: spec.step.clone(),
            });
        } else {
            return Err(err);
        }
        Ok(None)
    }
}
