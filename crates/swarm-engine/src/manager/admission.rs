//! Only the first writer may launch. A cancelled future can leave a durable
//! claim at any await point. Only `record_run` proves acceptance on reconnect.
use super::{
    Actor, EngineError, EngineManager, LaunchRequest, LaunchSpec, RunId, RunState, launch, lock,
};
use crate::approved_design;
use crate::execution::{
    Admission, AdmissionPermit, AdmitRunRequest, AuthenticatedScope, ExecutionState, Policy,
    ResourceLifecycle, RunReply,
};
use crate::rigour_floor::{self, ScopedFloorRequest};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};
#[cfg(test)]
use swarm_core::types::Rigour;
use swarm_store::{StoreError, execution::Binding};
use tokio::sync::{Mutex, RwLock};

#[cfg(test)]
mod tests;

// Only promote known resource failures to a retry signal after the no-launch
// marker commits. Invalid requests and uncertain launches stay fenced.
fn recorded_denial(error: EngineError) -> EngineError {
    let reason = match error {
        EngineError::Store(StoreError::ResourceBusy) => "resource capacity or path in use",
        EngineError::ResourceWait(reason) => reason,
        other => return other,
    };
    tracing::warn!(reason, "admission deferred before dispatch");
    EngineError::AdmissionDeferred
}

enum DispatchStage {
    Reserved,
    Preparing,
    Launching,
}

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
        self.bind_rigour(&mut candidate, request, policy).await?;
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
                    return Err(recorded_denial(error));
                }
            };
            let mut stage = DispatchStage::Reserved;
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
                self.dispatch(request, &permit, guard, lifecycle, &mut stage)
                    .await
            }
            .await;
            if let Err(mut err) = result {
                // Do not release a possibly accepted run's resources.
                if self.shared.hub.admission_run(&binding).await?.is_none() {
                    if permit.binding == binding && permit.reservation.run_id == binding.run_id {
                        // Either cleanup hook can release the scope. Publish the denial
                        // first so a replacement never looks like an abandoned launch.
                        if !matches!(stage, DispatchStage::Launching) {
                            self.retryable_denial(binding).await?;
                            err = recorded_denial(err);
                        }
                        if !matches!(stage, DispatchStage::Reserved) {
                            lifecycle.cleanup(&permit).await?;
                        }
                        guard.release(&permit).await?;
                    }
                    return Err(err);
                }
            }
        }
        self.read_admission(&binding, request).await
    }

    async fn bind_rigour(
        &self,
        candidate: &mut Binding,
        request: &AdmitRunRequest,
        policy: &Policy,
    ) -> Result<(), EngineError> {
        let key = candidate.claim_key.clone();
        let existing = self
            .shared
            .hub
            .execution_read(move |reader| reader.by_key(&key))
            .await?;
        let requested = request.rigour.unwrap_or_default();
        let changed = || EngineError::Conflict("admission payload changed".into());
        if let Some(record) = &existing
            && (record.binding.identity != candidate.identity
                || record.binding.policy["policy"] != candidate.policy["policy"]
                || record.binding.rigour_binding_or_legacy()?.actual_rigour != requested)
        {
            return Err(changed());
        }
        let repo = self
            .shared
            .hub
            .get_repo(&request.context.repo_id)
            .await?
            .ok_or_else(|| EngineError::Conflict("unregistered repository".into()))?;
        let approval_ref = request
            .approval_ref
            .clone()
            .map(TryInto::try_into)
            .transpose()?;
        let mut bound = rigour_floor::resolve_scoped_floor(ScopedFloorRequest {
            hub_home: &self.shared.opts.hub_home,
            repo_path: std::path::Path::new(&repo.path),
            context: &request.context,
            policy,
            requested,
            approval_ref: approval_ref.as_ref(),
            design_revision: request
                .design_revision
                .as_ref()
                .map(crate::execution::Identifier::as_str),
        })
        .await
        .map_err(|error| match error {
            EngineError::Preflight(_) if existing.is_some() => changed(),
            other => other,
        })?;

        // Preserve the original claim representation for pre-metadata retries.
        if let Some(record) = &existing
            && record.binding.policy.get("rigour_binding").is_none()
        {
            let legacy = record.binding.rigour_binding_or_legacy()?;
            bound.minimum_rigour = bound.minimum_rigour.max(legacy.minimum_rigour);
            if bound != legacy {
                return Err(changed());
            }
            return Ok(());
        }
        candidate.set_rigour_binding(&bound)?;
        let existing = existing.as_ref().map(|record| &record.binding);
        approved_design::bind(&self.shared.opts.hub_home, candidate, existing)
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
        let current = binding.clone();
        let (predecessor, first) = self
            .shared
            .hub
            .execution_read(move |reader| {
                Ok((
                    reader.by_run(&id)?,
                    reader.original_replacement(current, &id)?,
                ))
            })
            .await?;
        let predecessor = predecessor.ok_or_else(invalid)?.binding;
        let entry = self
            .shared
            .hub
            .admission_run(&predecessor)
            .await?
            .ok_or_else(invalid)?;
        if entry.repo_id != snapshot.repo_id || !entry.state.is_terminal() {
            return Err(invalid());
        }
        let previous = predecessor
            .rigour_binding_or_legacy()
            .map_err(|_err| invalid())?;
        rigour_floor::check_snapshot(
            &snapshot,
            &previous,
            predecessor.policy.get("rigour_binding").is_none(),
        )?;
        first
            .rigour_binding_or_legacy()?
            .check_successor(&previous, entry.rigour, snapshot.rigour)
            .map_err(|_err| invalid())?;
        approved_design::check_snapshot(&snapshot, Some(&predecessor))?;
        first.check_design_successor(&predecessor)?;
        // Older cancelled checkpoints may only carry the most recent confirmed
        // findings on the council. Preserve their distinct origin identities.
        let unresolved_defects = snapshot.delivery_status().blockers;
        let mut repair_attempts = snapshot.repair_attempts;
        for a in &mut repair_attempts {
            a.predecessor.get_or_insert_with(|| snapshot.run_id.clone());
        }
        Ok(Some(launch::Replacement {
            repair_attempts,
            completed_council_fix_rounds: snapshot.completed_council_fix_rounds,
            unresolved_defects,
            prev_council_head: snapshot.prev_council_head,
        }))
    }

    async fn dispatch(
        &self,
        request: &AdmitRunRequest,
        permit: &AdmissionPermit,
        guard: &dyn Admission,
        lifecycle: &dyn ResourceLifecycle,
        stage: &mut DispatchStage,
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
                rigour: permit.binding.rigour_binding_or_legacy()?.actual_rigour,
                max_cost_usd: permit.binding.policy["prerequisites"]["max_cost_usd"].as_f64(),
                opt_in_flags: std::collections::BTreeSet::new(),
                models: None,
            },
            repo,
            actor: Actor::Agent,
            cli_override_reason: None,
        };
        self.reap().await;
        *stage = DispatchStage::Preparing;
        lifecycle.prepare(permit).await?;
        *stage = DispatchStage::Launching;
        let runtime = launch::launch(&self.shared, req, Some((permit, guard))).await?;
        self.runs
            .lock()
            .await
            .insert(runtime.ctx.run_id.clone(), runtime);
        Ok(())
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
                || entry.rigour != binding.rigour_binding_or_legacy()?.actual_rigour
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
