//! Execution policy is immutable claim data. The transport supplies principals,
//! never a channel, model, path, budget increase or scheduler choice from text.
use super::ledger;
use super::{
    Actor, DecisionStatus, EngineError, EngineManager, ModelReassignment, ModelReassignmentInput,
    RunSnapshot, SchedulerAction, SchedulerEvent, WorkflowScheduler,
};
use crate::execution::{
    Action, AuthenticatedScope, C, Call, Cursor, Decisions, Event, ExecutionEventsReply,
    ExecutionEventsRequest, ExecutionSnapshotReply, ExecutionSnapshotRequest, ExecutionState,
    Pending, Policy, RecoverRunRequest, RelayDecisionRequest, RunReply,
};
use serde::Deserialize;
use serde_json::{Value, json};
use swarm_core::rigour_contract::BoundRigourMetadata;
use swarm_core::{gates::DecisionKind, scheduler::RunState};
use swarm_store::execution::Binding;

pub(super) fn denied() -> EngineError {
    EngineError::Conflict("execution recovery not authorized or no longer current".into())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RecoveryPolicy {
    pub models: Vec<String>,
    pub owned_paths: Vec<String>,
    pub max_cost_usd: f64,
    pub reassign_to: Option<String>,
    /// Owner-only permission to replace an unavailable blind judge once.
    #[serde(default)]
    pub auto_rotate_reviewers: bool,
    pub direct_principal: String,
    pub private_inbound: String,
    pub private_outbound: String,
    #[serde(default)]
    pub private_only: Vec<Action>,
}

pub(super) struct Bounds {
    recovery: RecoveryPolicy,
    rigour: BoundRigourMetadata,
    legacy: bool,
}

impl std::ops::Deref for Bounds {
    type Target = RecoveryPolicy;

    fn deref(&self) -> &Self::Target {
        &self.recovery
    }
}

impl std::ops::DerefMut for Bounds {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.recovery
    }
}

pub(super) fn policy(b: &Binding, c: &C, action: Action) -> Result<Bounds, EngineError> {
    let rigour = b.rigour_binding_or_legacy().map_err(|_err| denied())?;
    let mut raw = b.policy.clone();
    let limits: RecoveryPolicy = serde_json::from_value(
        raw.as_object_mut()
            .and_then(|o| o.remove("recovery"))
            .ok_or_else(denied)?,
    )?;
    if let Some(fields) = raw.as_object_mut() {
        fields.entry("max_retries").or_insert(json!(1));
    }
    let base: Policy = serde_json::from_value(raw.get("policy").cloned().unwrap_or(raw))?;
    if b.identity != serde_json::to_value(c)?
        || base.policy_version != c.policy_version
        || !base.actions.contains(&action)
        || (action == Action::Retry && base.max_retries == 0)
        || limits.models.is_empty()
        || limits.owned_paths.is_empty()
        || limits.max_cost_usd <= 0.0
    {
        return Err(denied());
    }
    Ok(Bounds {
        recovery: limits,
        rigour,
        legacy: b.policy.get("rigour_binding").is_none(),
    })
}

impl Bounds {
    pub(super) fn authorize(
        &self,
        scope: &AuthenticatedScope,
        c: &C,
        action: Action,
        relay: bool,
    ) -> Result<(), EngineError> {
        let p = &scope.principal;
        let private = p == &self.private_inbound || p == &self.private_outbound;
        if scope.workspace_id != c.workspace_id
            || scope.repo_id != c.repo_id
            || !scope.actions.contains(&action)
            || p.trim().is_empty()
            || if relay {
                !private || p == &self.direct_principal
            } else {
                private || p != &self.direct_principal || self.private_only.contains(&action)
            }
        {
            return Err(denied());
        }
        Ok(())
    }

    pub(super) fn within(&self, s: &RunSnapshot) -> bool {
        crate::rigour_floor::check_snapshot(s, &self.rigour, self.legacy).is_ok()
            && s.budget.max_cost_usd.is_some_and(|cap| {
                cap > 0.0
                    && cap <= self.max_cost_usd
                    && (0.0..cap).contains(&s.usage.cost_usd.unwrap_or_default())
            })
            && s.unreported_cost_turns == 0
            && s.peak_member_turns < s.budget.max_turns_per_worker
            && s.tickets
                .iter()
                .flat_map(|t| &t.owned_paths)
                .all(|path| self.owned_paths.contains(path))
    }

    pub(super) fn guard(
        &self,
        b: &Binding,
        s: &RunSnapshot,
        p: &Pending,
    ) -> Result<Value, EngineError> {
        let card = s.pending_card().ok_or_else(denied)?;
        if b.run_id != s.run_id
            || b.rigour_binding_or_legacy().map_err(|_err| denied())? != self.rigour
            || b.policy.get("rigour_binding").is_none() != self.legacy
            || b.identity["repo_id"] != json!(s.repo_id)
            || card.run_id != s.run_id
            || s.state != RunState::Paused
            || card.id != p.decision_id
            || s.run_root_head.as_ref() != Some(&p.revision)
            || !self.within(s)
            || s.decisions
                .iter()
                .filter(|d| d.status == DecisionStatus::Pending)
                .count()
                != 1
            || card.code_tree_oid != s.code_tree_oid
            || s.pause_reason != Some(swarm_core::scheduler::PauseReason::for_card(card.kind))
        {
            return Err(denied());
        }
        for r in &card.reruns {
            if let SchedulerAction::WakeCoordinatorKickoff { draft, .. } = &r.action
                && draft
                    .iter()
                    .flat_map(|t| &t.owned_paths)
                    .any(|path| !self.owned_paths.contains(path))
            {
                return Err(denied());
            }
        }
        match (p.action, card.kind) {
            (Action::Retry, DecisionKind::EnvironmentFault) if !card.reruns.is_empty() => (),
            (Action::Repair, DecisionKind::EnvironmentFault)
                if crate::manager_read::progress::repairable(card) => {}
            (Action::Reassign, DecisionKind::EnvironmentFault)
                if card.reruns.len() == 1
                    && card.reruns[0].step.starts_with("turn-")
                    && self
                        .reassign_to
                        .as_ref()
                        .is_some_and(|m| self.models.contains(m)) => {}
            (Action::ExtraFixRound, DecisionKind::CouncilEscalation)
            | (Action::RevisePlan, DecisionKind::PlanReview) => (),
            _ => return Err(denied()),
        }
        // The writer checks the immutable binding (context, run and policy).
        // Bind work inputs here. In-flight tasks can still settle while paused.
        let scopes = s
            .tickets
            .iter()
            .map(|t| (&t.id, &t.owned_paths))
            .collect::<std::collections::BTreeMap<_, _>>();
        let steps = card
            .reruns
            .iter()
            .map(|r| (&r.step, &r.action))
            .collect::<Vec<_>>();
        let mut guard = json!({
            "pending":p.identity(), "kind":card.kind, "tree":card.code_tree_oid,
            "gate":card.gate_id, "steps":steps, "owned_paths":scopes,
            "max_cost_usd":s.budget.max_cost_usd,
            "max_turns":s.budget.max_turns_per_worker, "models":s.models_override
        });
        // Keep outstanding legacy decisions comparable to their stored guards.
        if !self.legacy {
            guard["rigour_binding"] = json!(self.rigour);
        }
        Ok(guard)
    }
}

pub(super) fn event(
    p: &Pending,
    marker: String,
    reassignment: Option<ModelReassignment>,
) -> SchedulerEvent {
    let choice = choice(p.action);
    SchedulerEvent::DecisionResolved {
        card_id: p.decision_id.clone(),
        status: DecisionStatus::Approved,
        choice: Some(choice.into()),
        note: Some(marker),
        new_max_cost_usd: None,
        new_max_turns_per_worker: None,
        reassignment,
        drop_judge: None,
        actor: Actor::InRunCoordinator,
    }
}

pub(super) fn choice(action: Action) -> &'static str {
    match action {
        Action::Retry | Action::Repair => "rerun",
        Action::Reassign => "reassign",
        Action::ExtraFixRound => "fix_round",
        Action::RevisePlan => "revise_plan",
    }
}

// Only expose the same public categories as the execution journal. The
// historical payload can contain private step names, messages and errors.
fn legacy_event(event: &swarm_core::ports::DomainEvent) -> (&swarm_core::ids::RunId, &'static str) {
    use swarm_core::ports::DomainEvent;
    match event {
        DomainEvent::DecisionOpened { run_id, .. } => (run_id, "decision_opened"),
        DomainEvent::DecisionResolved { run_id, .. } => (run_id, "decision_resolved"),
        DomainEvent::StepRerunRequested { run_id, .. }
        | DomainEvent::ModelReassigned { run_id, .. } => (run_id, "recovery"),
        DomainEvent::RunCompleted { run_id, .. } | DomainEvent::CouncilReduced { run_id, .. } => {
            (run_id, "verification")
        }
        DomainEvent::RunStateChanged { run_id, .. }
        | DomainEvent::RunError { run_id, .. }
        | DomainEvent::MemberUpdated { run_id, .. }
        | DomainEvent::TicketStateChanged { run_id, .. }
        | DomainEvent::UsageRecorded { run_id, .. } => (run_id, "progress"),
    }
}

fn legacy_page(
    page: &ExecutionEventsRequest,
    high: u64,
    rows: Vec<swarm_store::StoredEvent>,
) -> Result<ExecutionEventsReply, EngineError> {
    let id = &page.run_id;
    let mut reply = ExecutionEventsReply {
        events: vec![],
        next_cursor: page.after_cursor,
        gap: high.checked_sub(page.after_cursor.get()) != Some(rows.len() as u64),
    };
    if !reply.gap {
        for row in rows.into_iter().take(usize::from(page.limit.get())) {
            let seq = u64::try_from(row.seq).map_err(|_err| denied())?;
            let (run, kind) = legacy_event(&row.event);
            if run != id || seq != reply.next_cursor.get() + 1 {
                return Err(denied());
            }
            reply.next_cursor = Cursor::try_from(seq).map_err(|_err| denied())?;
            reply.events.push(Event {
                cursor: reply.next_cursor,
                event_id: format!("execution.{id}.{seq}")
                    .try_into()
                    .map_err(|_err| denied())?,
                run_id: id.clone(),
                correlation_id: page.context.correlation_id.clone(),
                kind: kind.to_owned().try_into().map_err(|_err| denied())?,
                state: ExecutionState::Completed,
                actor: "engine".to_owned().try_into().map_err(|_err| denied())?,
            });
        }
    }
    Ok(reply)
}

impl EngineManager {
    /// Historical evidence links stored a bare policy against an already
    /// completed ordinary run. They have no scoped admission or Hub journal.
    /// Read only the immutable run log, never issue a lease or claim delivery.
    pub async fn legacy_execution_evidence(
        &self,
        request: &ExecutionSnapshotRequest,
        policy: &Policy,
        page: Option<&ExecutionEventsRequest>,
    ) -> Result<(ExecutionSnapshotReply, Option<ExecutionEventsReply>), EngineError> {
        let id = &request.run_id;
        let c = &request.context;
        let key = id.clone();
        let record = self
            .hub()
            .execution_read(move |r| {
                let record = r.by_run(&key)?;
                if let Some(link) = &record
                    && r.head(&link.binding)? != 0
                {
                    return Ok(None);
                }
                Ok(record)
            })
            .await?
            .ok_or_else(denied)?;
        if record.binding.identity != json!(c)
            || record.binding.policy != json!(policy)
            || record.binding.rigour_binding()?.is_some()
            || record.state != swarm_store::execution::ExecutionState::default()
            || policy.policy_version != c.policy_version
            || page.is_some_and(|p| p.context != *c || p.run_id != *id)
        {
            return Err(denied());
        }
        let entry = self.run_entry(id).await?;
        if entry.state != RunState::Completed
            || entry.repo_id != c.repo_id
            || entry.base_sha != c.base_sha
            || entry.rigour >= swarm_core::types::Rigour::Standard
        {
            return Err(denied());
        }
        let repo = self.repo(&entry.repo_id).await?;
        let bound = crate::rigour_floor::resolve_ordinary_floor(
            crate::rigour_floor::OrdinaryFloorRequest {
                hub_home: &self.options().hub_home,
                repo_path: std::path::Path::new(&repo.path),
                repo_id: &entry.repo_id,
                base_sha: &entry.base_sha,
                requested: entry.rigour,
            },
        )
        .await?;
        // For a snapshot only the high-water mark is needed.
        let after = page.map_or(i64::MAX as u64, |p| p.after_cursor.get());
        let (snapshot, high, rows) = self.run_store(id).await?.execution_source(after).await?;
        let snap = snapshot.ok_or_else(denied)?;
        if snap.run_id != *id
            || snap.repo_id != entry.repo_id
            || snap.state != entry.state
            || snap.approval_ref.is_some()
            || snap.formal_proof.is_some()
        {
            return Err(denied());
        }
        crate::rigour_floor::check_snapshot(&snap, &bound, false)?;
        let state = ExecutionState::Completed;
        let view = ExecutionSnapshotReply {
            run_id: id.clone(),
            state,
            cursor: Cursor::try_from(high).map_err(|_err| denied())?,
            leases: vec![],
            decisions: vec![],
            receipt: crate::final_checks::receipt::build_with_binding(
                &snap,
                &entry.base_sha,
                false,
                &std::collections::BTreeMap::new(),
                Some(&bound),
            ),
        };
        let reply = page.map(|p| legacy_page(p, high, rows)).transpose()?;
        Ok((view, reply))
    }

    /// Retry a failed startup for an authenticated paused scope. The caller
    /// verifies that this Hub still owns the session under the runtime lock.
    pub async fn restore_paused_scope(
        &self,
        binding: &Binding,
        current_session: impl FnOnce() -> bool + Send,
    ) -> Result<(), EngineError> {
        let id = &binding.run_id;
        let mut runs = self.runs.lock().await;
        if runs.contains_key(id) {
            return Ok(());
        }
        if !self.options().resume_runs
            || binding.policy["resource"] != "scope"
            || !current_session()
        {
            return Err(denied());
        }
        let entry = self.run_entry(id).await?;
        let expected = binding.clone();
        self.hub()
            .execution_read(move |r| r.checked(&expected))
            .await?;
        if entry.state != RunState::Paused || self.hub().scoped_owner(id.clone()).await?.is_none() {
            return Err(denied());
        }
        let store = swarm_store::RunStore::open(self.shared.run_db_dir(id).join("run.db")).await?;
        if store
            .load_snapshot()
            .await?
            .is_none_or(|s| s.state != RunState::Paused)
        {
            return Err(denied());
        }
        // Reuse startup's pinned floor, approval, workspace and preflight checks.
        let runtime = crate::launch::resume(&self.shared, &entry)
            .await?
            .ok_or_else(denied)?;
        let ctx = std::sync::Arc::clone(&runtime.ctx);
        runs.insert(id.clone(), runtime);
        drop(runs);
        // The loop rotates the persisted lease before processing recovery.
        // Do not race that rotation with the first decision guard.
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while crate::runtime::fence::lease(&ctx).is_err() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_err| denied())
    }

    async fn checked_guard(
        &self,
        b: &Binding,
        p: &Pending,
        limits: &Bounds,
    ) -> Result<Value, EngineError> {
        let ctx = self.live(&b.run_id).await?;
        if b.identity["base_sha"] != json!(ctx.base_sha)
            || swarm_git::tree::rev_parse_head(ctx.workspaces.run_root_path()).await? != p.revision
        {
            return Err(denied());
        }
        // Resume renews the reservation against live trusted floors and approvals.
        crate::runtime::fence::resume(&ctx).await?;
        let view = self.controls_view(&b.run_id).await?;
        let mut models = view
            .role_models
            .values()
            .chain(view.member_models.values())
            .chain(view.lens_models.values())
            .peekable();
        if models.peek().is_none()
            || models.any(|m| {
                !limits
                    .models
                    .contains(&format!("{}/{}", m.provider, m.model))
            })
        {
            return Err(denied());
        }
        let snap = ctx.snap();
        let mut guard = limits.guard(b, &snap, p)?;
        // Validate every live member above, but only explicit member pins
        // define routing. The roster itself can grow as other turns finish.
        let pins = snap
            .model_reassignments
            .iter()
            .filter_map(|change| {
                let super::ModelTarget::Member(name) = &change.target else {
                    return None;
                };
                view.member_models.get(name).map(|model| (name, model))
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        guard["effective"] = json!([view.role_models, pins, view.lens_models]);
        Ok(guard)
    }

    /// Applies an explicitly authorized pending action or returns its recorded result.
    pub async fn recover_run_v1(
        &self,
        scope: &AuthenticatedScope,
        r: &RecoverRunRequest,
    ) -> Result<RunReply, EngineError> {
        self.apply_execution(scope, r, None).await
    }

    /// Consumes a reply from one of the policy-bound private principals.
    pub async fn relay_decision_v1(
        &self,
        scope: &AuthenticatedScope,
        r: &RelayDecisionRequest,
    ) -> Result<RunReply, EngineError> {
        let request = RecoverRunRequest {
            context: r.context.clone(),
            run_id: r.run_id.clone(),
            request_id: r.request_id.clone(),
            decision_id: r.decision_id.clone(),
            action: r.action,
            revision: r.revision.clone(),
        };
        self.apply_execution(scope, &request, Some(r)).await
    }

    async fn apply_execution(
        &self,
        scope: &AuthenticatedScope,
        r: &RecoverRunRequest,
        relay: Option<&RelayDecisionRequest>,
    ) -> Result<RunReply, EngineError> {
        let hub = &self.shared.hub;
        let id = r.run_id.clone();
        let record = hub
            .execution_read(move |reader| reader.by_run(&id))
            .await?
            .ok_or_else(denied)?;
        let b = record.binding;
        let limits = policy(&b, &r.context, r.action)?;
        limits.authorize(scope, &r.context, r.action, relay.is_some())?;
        let op = ledger::Operation::new(r, relay, &scope.principal);
        if let Some(reply) = op.replay(&record.state)? {
            return Ok(reply);
        }
        let prior = record.state.outcomes.get(r.request_id.as_str());
        if prior.is_some() {
            let snap = self.snapshot(&b.run_id).await?;
            crate::rigour_floor::check_snapshot(&snap, &limits.rigour, limits.legacy)?;
            if snap
                .pending_card()
                .is_none_or(|card| card.id != r.decision_id)
            {
                return op.reconcile(hub, &b, &snap).await;
            }
        }
        let guard = self.checked_guard(&b, &op.pending, &limits).await?;
        let approved = relay.is_none_or(|v| v.approved);
        let assignment = if approved && r.action == Action::Reassign {
            let (provider, model) = limits
                .reassign_to
                .as_deref()
                .and_then(|m| m.split_once('/'))
                .ok_or_else(denied)?;
            let a = self
                .prepare_decision_reassignment(
                    &r.run_id,
                    &r.decision_id,
                    ModelReassignmentInput {
                        provider: provider.into(),
                        model: model.into(),
                        target: None,
                        driver: None,
                        override_family_rule: false,
                        reason: None,
                    },
                    Actor::Agent,
                )
                .await?;
            if a.provider != provider || a.model != model {
                return Err(denied());
            }
            Some(a)
        } else {
            None
        };
        let event = event(&op.pending, op.marker(), assignment);
        if approved {
            let mut preview = self.snapshot(&r.run_id).await?;
            if WorkflowScheduler::advance(&mut preview, event.clone())?
                .iter()
                .all(|a| matches!(a, SchedulerAction::ResumeRun))
                || preview.state == RunState::Paused
            {
                return Err(denied());
            }
        }
        if let Some(entry) = prior {
            if !approved || entry["guard"] != guard {
                return Err(denied());
            }
        } else {
            op.reserve(hub, &b, &guard, approved).await?;
        }
        if !approved {
            return Ok(op.refusal());
        }
        if self.checked_guard(&b, &op.pending, &limits).await? != guard {
            return Err(denied());
        }
        self.submit(&b.run_id, event).await?;
        op.reconcile(hub, &b, &self.snapshot(&b.run_id).await?)
            .await
    }
}

impl Decisions for EngineManager {
    fn issue<'a>(&'a self, b: &'a Binding, p: Pending) -> Call<'a, ()> {
        Box::pin(async move {
            let c: C = serde_json::from_value(b.identity.clone())?;
            let limits = policy(b, &c, p.action)?;
            let guard = self.checked_guard(b, &p, &limits).await?;
            ledger::issue(&self.shared.hub, b, p, guard).await
        })
    }
    fn consume<'a>(
        &'a self,
        scope: &'a AuthenticatedScope,
        r: &'a RelayDecisionRequest,
    ) -> Call<'a, RunReply> {
        Box::pin(self.relay_decision_v1(scope, r))
    }
}
