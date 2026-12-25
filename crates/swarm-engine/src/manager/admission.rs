//! Only the first writer may launch. A cancelled future can leave a durable
//! claim at any await point. Only `record_run` proves acceptance on reconnect.
use super::{
    Actor, EngineError, EngineManager, LaunchRequest, LaunchSpec, RunId, RunState, launch, lock,
};
use crate::execution::{
    Admission, AdmissionPermit, AdmitRunRequest, AuthenticatedScope, ExecutionState, Policy,
    ResourceLifecycle, RunReply,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};
use swarm_core::types::Rigour;
use swarm_store::{StoreError, execution::Binding};
use tokio::sync::{Mutex, RwLock};

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(super) struct Locks {
    pub(super) lifecycle: RwLock<()>,
    keys: std::sync::Mutex<HashMap<String, Weak<Mutex<()>>>>,
}

impl Locks {
    fn for_key(&self, key: &str) -> Arc<Mutex<()>> {
        let mut keys = lock(&self.keys);
        keys.retain(|_, v| v.strong_count() > 0);
        if let Some(existing) = keys.get(key).and_then(Weak::upgrade) {
            return existing;
        }
        let gate = Arc::new(Mutex::new(()));
        keys.insert(key.to_owned(), Arc::downgrade(&gate));
        gate
    }
}

impl AdmitRunRequest {
    /// Key for `Admission::reserve` to look up the already persisted binding.
    pub fn claim_key(&self) -> Result<String, EngineError> {
        let c = &self.context;
        Ok(serde_json::to_string(&(
            &c.workspace_id,
            &c.issue_uuid,
            &c.brief_revision,
            c.attempt,
        ))?)
    }
}

impl EngineManager {
    /// The authenticated caller supplies the approved policy, resource and
    /// prerequisite policy from trusted configuration, never tool arguments.
    /// The guard reserves against the pre-existing claim and checks live policy.
    pub async fn admit_run_v1(
        &self,
        scope: &AuthenticatedScope,
        request: &AdmitRunRequest,
        policy: &Policy,
        resource: &str,
        prerequisites: &Value,
        (guard, lifecycle): (&dyn Admission, &dyn ResourceLifecycle),
    ) -> Result<RunReply, EngineError> {
        let c = &request.context;
        if scope.workspace_id != c.workspace_id
            || scope.repo_id != c.repo_id
            || scope.principal.trim().is_empty()
            || policy.policy_version != c.policy_version
        {
            return Err(EngineError::Conflict("scope or policy mismatch".into()));
        }
        if request.title.trim().is_empty()
            || request.goal.trim().is_empty()
            || resource.trim().is_empty()
            || prerequisites.is_null()
        {
            return Err(EngineError::InvalidInput("incomplete admission".into()));
        }
        let _active = self.admissions.lifecycle.read().await;
        if lock(&self.hub_lock).is_none() {
            return Err(EngineError::Conflict("engine closed".into()));
        }
        let claim_key = request.claim_key()?;
        let gate = self.admissions.for_key(&claim_key);
        let _owner = gate.lock().await;
        let mut candidate = Binding {
            claim_key,
            run_id: RunId::parse(&format!("run-{}", crate::time::short_uuid(32)))?,
            identity: serde_json::to_value(c)?,
            policy: json!({"title":request.title,"goal":request.goal,"policy":policy,"resource":resource,"prerequisites":prerequisites,"recovery":prerequisites.get("recovery")}),
        };
        if let Some(id) = &request.predecessor_run_id {
            candidate.policy["predecessor_run_id"] = json!(id);
        }
        if !request.issue_requirements.is_empty() {
            candidate.policy["issue_requirements"] = json!(request.issue_requirements);
        }
        let (binding, fresh) =
            self.shared
                .hub
                .claim_admission(candidate)
                .await
                .map_err(|e| match e {
                    StoreError::ConstraintViolation(reason) => EngineError::Conflict(reason),
                    other => other.into(),
                })?;
        if fresh {
            let permit = match guard.reserve(scope, request).await {
                Ok(permit) => permit,
                Err(error) => {
                    self.retryable_denial(binding).await?;
                    return Err(error);
                }
            };
            let mut launching = false;
            let result = async {
                if permit.context != *c
                    || permit.binding != binding
                    || permit.policy != *policy
                    || permit.reservation.resource
                        != if resource == "scope" {
                            format!("scope:{}", binding.run_id)
                        } else {
                            resource.to_owned()
                        }
                    || permit.reservation.run_id != binding.run_id
                {
                    return Err(EngineError::Conflict("invalid admission permit".into()));
                }
                guard.revalidate(&permit).await?;
                self.dispatch(request, &permit, guard, lifecycle, &mut launching)
                    .await
            }
            .await;
            if let Err(err) = result {
                // Do not release a possibly accepted run's resources.
                if self.shared.hub.admission_run(&binding).await?.is_none() {
                    if permit.binding == binding && permit.reservation.run_id == binding.run_id {
                        guard.release(&permit).await?;
                        if !launching {
                            self.retryable_denial(binding).await?;
                        }
                    }
                    return Err(err);
                }
            }
        }
        self.read_admission(&binding, request).await
    }

    async fn retryable_denial(&self, binding: Binding) -> Result<(), EngineError> {
        self.shared
            .hub
            .execution_write(move |w| {
                w.update(&binding, |s| {
                    s.outcomes.insert("admission:denied".into(), json!(true));
                    Ok(())
                })
            })
            .await?;
        Ok(())
    }

    async fn replacement(
        &self,
        binding: &Binding,
    ) -> Result<Option<launch::Replacement>, EngineError> {
        let Some(value) = binding.policy.get("predecessor_run_id") else {
            return Ok(None);
        };
        let invalid = || EngineError::Conflict("invalid predecessor checkpoint".into());
        let id: RunId = serde_json::from_value(value.clone()).map_err(|_err| invalid())?;
        let db = self.shared.run_db_dir(&id).join("run.db");
        if !db.is_file() {
            return Err(invalid());
        }
        let snapshot = swarm_store::RunStore::open(db)
            .await
            .map_err(|_err| invalid())?
            .load_snapshot()
            .await
            .map_err(|_err| invalid())?
            .ok_or_else(invalid)?;
        if snapshot.run_id != id
            || binding.identity["repo_id"] != snapshot.repo_id.as_str()
            || !snapshot.state.is_terminal()
        {
            return Err(invalid());
        }
        Ok(Some(launch::Replacement {
            completed_council_fix_rounds: snapshot.completed_council_fix_rounds,
            unresolved_defects: snapshot.unresolved_defects,
            prev_council_head: snapshot.prev_council_head,
        }))
    }

    async fn dispatch(
        &self,
        request: &AdmitRunRequest,
        permit: &AdmissionPermit,
        guard: &dyn Admission,
        lifecycle: &dyn ResourceLifecycle,
        launching: &mut bool,
    ) -> Result<(), EngineError> {
        let repo = self.repo(&request.context.repo_id).await?;
        if swarm_git::tree::rev_parse_head(std::path::Path::new(&repo.path)).await?
            != request.context.base_sha
        {
            return Err(EngineError::Conflict(
                "approved base differs from HEAD".into(),
            ));
        }
        let req = LaunchRequest {
            replacement: self.replacement(&permit.binding).await?,
            spec: LaunchSpec {
                repo_id: repo.id.clone(),
                title: request.title.clone(),
                goal: request.goal.clone(),
                rigour: Rigour::Standard,
                max_cost_usd: permit.binding.policy["prerequisites"]["max_cost_usd"].as_f64(),
                opt_in_flags: std::collections::BTreeSet::new(),
                models: None,
            },
            repo,
            actor: Actor::Agent,
            cli_override_reason: None,
        };
        self.reap().await;
        let launched = async {
            lifecycle.prepare(permit).await?;
            *launching = true;
            launch::launch(&self.shared, req, Some((permit, guard))).await
        }
        .await;
        match launched {
            Ok(runtime) => {
                self.runs
                    .lock()
                    .await
                    .insert(runtime.ctx.run_id.clone(), runtime);
                Ok(())
            }
            Err(err) => {
                if self
                    .shared
                    .hub
                    .admission_run(&permit.binding)
                    .await?
                    .is_none()
                {
                    lifecycle.cleanup(permit).await?;
                }
                Err(err)
            }
        }
    }

    async fn read_admission(
        &self,
        binding: &Binding,
        request: &AdmitRunRequest,
    ) -> Result<RunReply, EngineError> {
        let run = self.shared.hub.admission_run(binding).await?;
        let state = if let Some(entry) = run {
            if entry.repo_id != request.context.repo_id
                || entry.base_sha != request.context.base_sha
                || entry.title != request.title
                || entry.goal != request.goal
                || entry.rigour != Rigour::Standard
            {
                return Err(EngineError::Conflict("accepted run mismatch".into()));
            }
            match entry.state {
                RunState::Planning => ExecutionState::Planning,
                RunState::Running => ExecutionState::Running,
                RunState::Paused => ExecutionState::Paused,
                RunState::FinalVerification => ExecutionState::FinalVerification,
                RunState::BlindCouncil => ExecutionState::BlindCouncil,
                RunState::Completed => ExecutionState::Completed,
                RunState::Cancelled => ExecutionState::Cancelled,
            }
        } else {
            ExecutionState::Held
        };
        Ok(RunReply {
            run_id: binding.run_id.clone(),
            state,
        })
    }
}
