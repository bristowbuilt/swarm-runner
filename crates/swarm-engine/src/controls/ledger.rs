//! Hub writer serializes claims. A scheduler card's resolution note is the
//! durable witness in run.db across the gap between dispatch and publication.
use super::{DecisionStatus, EngineError, RunSnapshot, recovery::denied};
use crate::execution::{
    ExecutionState as State, Pending, RecoverRunRequest, RelayDecisionRequest, RunReply,
};
use serde_json::{Value, json};
use swarm_store::{
    HubStore, StoreError,
    execution::{Binding, ExecutionState, ExecutionWriter},
};

fn conflict() -> StoreError {
    StoreError::ConstraintViolation("decision already claimed or mismatched".into())
}

fn retry_available(b: &Binding, state: &ExecutionState) -> bool {
    let max = b.policy.get("policy").unwrap_or(&b.policy)["max_retries"]
        .as_u64()
        .unwrap_or(1);
    state.retries.values().map(|n| u64::from(*n)).sum::<u64>() < max
}

fn publish(
    w: &ExecutionWriter<'_>,
    b: &Binding,
    kind: &str,
    state: State,
) -> Result<(), StoreError> {
    let cursor = w.reader().head(b)? + 1;
    let event = json!({
        "cursor":cursor, "event_id":format!("recovery-{}-{cursor}",b.run_id),
        "run_id":b.run_id, "correlation_id":b.identity["correlation_id"],
        "kind":kind, "state":state, "actor":"execution"
    });
    w.append(b, &event)?;
    w.update(b, |s| {
        if s.projection.is_null() {
            s.projection = json!({"run_id":b.run_id,"leases":[],"receipt":null});
        }
        s.projection["cursor"] = json!(cursor);
        s.projection["state"] = json!(state);
        s.projection["decisions"] = json!(
            s.pending
                .values()
                .map(|v| &v["pending"])
                .collect::<Vec<_>>()
        );
        Ok(())
    })
}

pub(super) async fn issue(
    hub: &HubStore,
    b: &Binding,
    p: Pending,
    guard: Value,
) -> Result<(), EngineError> {
    let b = b.clone();
    hub.execution_write(move |w| {
        let key = p.decision_id.to_string();
        let new = w.update(&b, |s| {
            if s.outcomes.contains_key(&format!("decision:{key}")) {
                return Err(conflict());
            }
            if p.action == crate::execution::Action::Retry && !retry_available(&b, s) {
                return Err(conflict());
            }
            s.pending
                .retain(|_, v| v["pending"]["decision_id"] == json!(p.decision_id));
            if let Some(old) = s
                .pending
                .values()
                .find(|v| v["pending"]["action"] == json!(p.action))
            {
                return if old == &guard {
                    Ok(false)
                } else {
                    Err(conflict())
                };
            }
            let slot = if s.pending.is_empty() {
                key
            } else {
                format!("{key}:{:?}", p.action)
            };
            s.pending.insert(slot, guard);
            Ok(true)
        })?;
        if new {
            publish(w, &b, "decision_pending", State::Paused)?;
        }
        Ok(())
    })
    .await?;
    Ok(())
}

#[derive(Clone)]
pub(super) struct Operation {
    pub pending: Pending,
    id: String,
    identity: Value,
    run: swarm_core::ids::RunId,
}

impl Operation {
    pub(super) fn new(
        r: &RecoverRunRequest,
        relay: Option<&RelayDecisionRequest>,
        principal: &str,
    ) -> Self {
        Self {
            pending: Pending {
                decision_id: r.decision_id.clone(),
                revision: r.revision.clone(),
                action: r.action,
                private_only: None,
                blocker_reason: None,
            },
            id: r.request_id.as_str().into(),
            identity: json!({"request":r,"relay":relay,"principal":principal}),
            run: r.run_id.clone(),
        }
    }
    pub(super) fn marker(&self) -> String {
        format!("execution:{}", self.id)
    }
    pub(super) fn refusal(&self) -> RunReply {
        RunReply {
            run_id: self.run.clone(),
            state: State::Paused,
        }
    }

    pub(super) fn replay(&self, s: &ExecutionState) -> Result<Option<RunReply>, EngineError> {
        let Some(entry) = s.outcomes.get(&self.id) else {
            return Ok(None);
        };
        if entry["identity"] != self.identity {
            return Err(denied());
        }
        entry
            .get("reply")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(Into::into)
    }

    pub(super) async fn reserve(
        &self,
        hub: &HubStore,
        b: &Binding,
        guard: &Value,
        approved: bool,
    ) -> Result<(), EngineError> {
        let (op, b, guard) = (self.clone(), b.clone(), guard.clone());
        hub.execution_write(move |w| {
            // A non-expiring, namespaced fence makes request IDs unique even
            // across distinct claims. It rolls back with any failed validation.
            w.reserve(&b, &format!("execution-request:{}", op.id), 0, i64::MAX)?;
            w.update(&b, |s| {
                let key = op.pending.decision_id.to_string();
                let consumed = format!("decision:{key}");
                if s.outcomes.contains_key(&op.id)
                    || s.outcomes.contains_key(&consumed)
                    || !s
                        .pending
                        .values()
                        .any(|v| v == &guard && v["pending"] == json!(op.pending))
                {
                    return Err(conflict());
                }
                if let Some(reference) = op.identity["relay"]["decision_ref"].as_str()
                    && (reference.len() > 128
                        || s.outcomes
                            .insert(format!("ref:{reference}"), json!(op.id))
                            .is_some())
                {
                    return Err(conflict());
                }
                if approved && op.pending.action == crate::execution::Action::Retry {
                    if !retry_available(&b, s) {
                        return Err(conflict());
                    }
                    *s.retries.entry("requested".into()).or_default() += 1;
                }
                let mut entry = json!({"identity":op.identity,"guard":guard});
                if !approved {
                    entry["reply"] = json!(op.refusal());
                }
                s.pending.clear();
                s.outcomes.insert(consumed, json!(op.id));
                s.outcomes.insert(op.id, entry);
                Ok(())
            })?;
            if approved {
                publish(w, &b, "recovery_claimed", State::Held)
            } else {
                publish(w, &b, "decision_refused", State::Paused)
            }
        })
        .await?;
        Ok(())
    }

    pub(super) async fn reconcile(
        &self,
        hub: &HubStore,
        b: &Binding,
        snap: &RunSnapshot,
    ) -> Result<RunReply, EngineError> {
        let marker = self.marker();
        if snap.run_id != self.run
            || !snap.decisions.iter().any(|d| {
                d.id == self.pending.decision_id
                    && d.run_id == self.run
                    && d.status == DecisionStatus::Approved
                    && d.resolution_choice.as_deref()
                        == Some(super::recovery::choice(self.pending.action))
                    && d.resolution_note.as_ref() == Some(&marker)
            })
        {
            return Err(denied());
        }
        let state: State = serde_json::from_value(json!(snap.state))?;
        let reply = RunReply {
            run_id: self.run.clone(),
            state,
        };
        let (op, b) = (self.clone(), b.clone());
        let value = hub
            .execution_write(move |w| {
                let entry = w
                    .reader()
                    .checked(&b)?
                    .outcomes
                    .remove(&op.id)
                    .ok_or_else(conflict)?;
                if entry["identity"] != op.identity {
                    return Err(conflict());
                }
                if let Some(result) = entry.get("reply") {
                    return Ok(result.clone());
                }
                w.update(&b, |s| {
                    s.outcomes.get_mut(&op.id).ok_or_else(conflict)?["reply"] = json!(reply);
                    Ok(())
                })?;
                publish(w, &b, "recovery_applied", state)?;
                Ok(json!(reply))
            })
            .await?;
        Ok(serde_json::from_value(value)?)
    }
}

/// Unbound runs keep their own supervisor policy. For execution runs the
/// durable claim is spent before the supervisor can schedule another attempt.
pub(super) async fn permit_supervisor_retry(
    hub: &HubStore,
    snap: &RunSnapshot,
    model: &str,
    class: swarm_drivers::recovery::FailureClass,
) -> Result<bool, EngineError> {
    use crate::execution::{Action, C};
    use swarm_core::scheduler::RunState;
    use swarm_drivers::recovery::FailureClass;
    let id = snap.run_id.clone();
    let Some(record) = hub.execution_read(move |r| r.by_run(&id)).await? else {
        return Ok(true);
    };
    if !matches!(class, FailureClass::Transient | FailureClass::RateLimited)
        || snap.state == RunState::Paused
        || snap.state.is_terminal()
        || snap.pending_card().is_some()
    {
        return Ok(false);
    }
    let b = record.binding;
    let c: C = serde_json::from_value(b.identity.clone())?;
    let limits = super::recovery::policy(&b, &c, Action::Retry)?;
    if c.repo_id != snap.repo_id
        || !limits.within(snap)
        || !limits.models.iter().any(|m| m == model)
        || limits.private_only.contains(&Action::Retry)
    {
        return Ok(false);
    }
    reserve_attempt(hub, snap, b, "transient", "transient_retry").await
}

/// A reviewer outage is distinct from a broken build or a transient call.
/// Do not enter the general supervisor retry loop. Only a scoped, owner-enabled
/// blind council may replace a judge, and every routable model must be in scope.
pub(super) async fn permit_rotation(
    hub: &HubStore,
    snap: &RunSnapshot,
    models: &[String],
) -> Result<bool, EngineError> {
    use crate::execution::{Action, C};
    use swarm_core::scheduler::RunState;
    if snap.state != RunState::BlindCouncil
        || snap.pending_card().is_some()
        || snap.council.as_ref().is_none_or(|round| {
            round.status != swarm_core::council::CouncilStatus::Judging
                || round.degraded_single_family
                || round.is_reduced()
                || Some(&round.head_sha) != snap.run_root_head.as_ref()
                || Some(&round.code_tree_oid) != snap.code_tree_oid.as_ref()
        })
        || !snap.model_reassignments.is_empty()
        || models.is_empty()
    {
        return Ok(false);
    }
    let id = snap.run_id.clone();
    let Some(record) = hub.execution_read(move |r| r.by_run(&id)).await? else {
        return Ok(false);
    };
    let b = record.binding;
    let c: C = serde_json::from_value(b.identity.clone())?;
    let limits = super::recovery::policy(&b, &c, Action::Reassign)?;
    if !limits.auto_rotate_reviewers
        || limits.private_only.contains(&Action::Reassign)
        || !limits.within(snap)
        || c.repo_id != snap.repo_id
        || models.iter().any(|m| !limits.models.contains(m))
    {
        return Ok(false);
    }
    reserve_attempt(hub, snap, b, "judge_rotation", "reviewer_rotation_reserved").await
}

async fn reserve_attempt(
    hub: &HubStore,
    snap: &RunSnapshot,
    b: Binding,
    key: &'static str,
    event: &'static str,
) -> Result<bool, EngineError> {
    let state: State = serde_json::from_value(json!(snap.state))?;
    Ok(hub
        .execution_write(move |w| {
            let first = w.update(&b, |s| {
                if !s.pending.is_empty() || s.retries.contains_key(key) || !retry_available(&b, s) {
                    return Ok(false);
                }
                s.retries.insert(key.into(), 1);
                Ok(true)
            })?;
            if first {
                publish(w, &b, event, state)?;
            }
            Ok(first)
        })
        .await?)
}
